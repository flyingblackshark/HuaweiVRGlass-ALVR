#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
    sockets::AnnouncerSocket,
    statistics::StatisticsManager,
    storage::Config,
    thermal::ThermalMonitor,
};
use alvr_common::{
    ALVR_VERSION, AnyhowToCon, ConResult, ConnectionError, ConnectionState, LifecycleState,
    dbg_connection, debug, error, info,
    parking_lot::{Condvar, Mutex, RwLock},
    wait_rwlock, warn,
};
use alvr_packets::{
    AUDIO, CONTROL, ClientConnectionResult, ClientControlPacket, ClientStatistics,
    ConnectionAcceptedInfo, HAPTICS, Haptics, STATISTICS, ServerControlPacket, StreamConfigPacket,
    TRACKING, TrackingData, VIDEO, VideoPacketHeader, VideoStreamingCapabilities,
    VideoStreamingCapabilitiesExt,
};
use alvr_session::{SocketTransport, settings_schema::Switch};
use alvr_sockets::{
    HandshakeConnection, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType, ServerConnectionResult,
    SocketConnection, SocketConnectionConfig, StreamSender,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "android")]
use crate::audio;
#[cfg(not(target_os = "android"))]
use alvr_audio as audio;

const INITIAL_MESSAGE: &str = concat!(
    "Searching for streamer...\n",
    "Open ALVR on your PC then click \"Trust\"\n",
    "next to the device entry",
);
const SUCCESS_CONNECT_MESSAGE: &str = "Successful connection!\nPlease wait...";
const STREAM_STARTING_MESSAGE: &str = "The stream will begin soon\nPlease wait...";
const SERVER_RESTART_MESSAGE: &str = "The streamer is restarting\nPlease wait...";
const SERVER_DISCONNECTED_MESSAGE: &str = "The streamer has disconnected.";
const CONNECTION_TIMEOUT_MESSAGE: &str = "Connection timeout.";
const VIDEO_PARSE_ERROR_MESSAGE: &str =
    "Failed to parse video packet.\nPlease check streamer and client version compatibility.";

const SOCKET_INIT_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const DIRECT_CONNECT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const CONNECTION_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const IDR_REQUEST_COOLDOWN: Duration = Duration::from_millis(250);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream
const VIDEO_FRAME_METADATA_HISTORY_SIZE: usize = 128;
const MAX_CONSECUTIVE_VIDEO_PARSE_ERRORS: usize = 5;

struct IdrRequestCooldown {
    cooldown: Duration,
    last_request: Option<Instant>,
}

impl IdrRequestCooldown {
    fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_request: None,
        }
    }

    fn should_request(&mut self, now: Instant) -> bool {
        let allow = match self.last_request {
            Some(last) => now.saturating_duration_since(last) >= self.cooldown,
            None => true,
        };
        if allow {
            self.last_request = Some(now);
        }
        allow
    }

    fn reset(&mut self) {
        self.last_request = None;
    }
}

#[derive(Default)]
struct VideoParseErrorTracker {
    consecutive_errors: usize,
}

impl VideoParseErrorTracker {
    fn record_success(&mut self) {
        self.consecutive_errors = 0;
    }

    fn record_error(&mut self) -> bool {
        self.consecutive_errors += 1;
        self.consecutive_errors >= MAX_CONSECUTIVE_VIDEO_PARSE_ERRORS
    }

    fn consecutive_errors(&self) -> usize {
        self.consecutive_errors
    }
}

struct ScopedLockGuard<F: FnOnce()> {
    on_drop: Option<F>,
}

impl<F: FnOnce()> ScopedLockGuard<F> {
    fn new(on_acquire: impl FnOnce(), on_drop: F) -> Self {
        on_acquire();
        Self {
            on_drop: Some(on_drop),
        }
    }
}

impl<F: FnOnce()> Drop for ScopedLockGuard<F> {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

fn acquire_multicast_lock_guard() -> ScopedLockGuard<fn()> {
    ScopedLockGuard::new(
        || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_multicast_lock(true);
        },
        || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_multicast_lock(false);
        },
    )
}

fn acquire_wifi_lock_guard() -> ScopedLockGuard<fn()> {
    ScopedLockGuard::new(
        || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_wifi_lock(true);
        },
        || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_wifi_lock(false);
        },
    )
}

pub type DecoderCallback = dyn FnMut(Duration, &[u8]) -> bool + Send;

#[derive(Default)]
pub struct ConnectionContext {
    pub state: RwLock<ConnectionState>,
    pub disconnected_notif: Condvar,
    pub control_sender: Mutex<Option<StreamSender<ClientControlPacket>>>,
    pub tracking_sender: Mutex<Option<StreamSender<TrackingData>>>,
    pub statistics_sender: Mutex<Option<StreamSender<ClientStatistics>>>,
    pub statistics_manager: Mutex<Option<StatisticsManager>>,
    pub decoder_callback: Mutex<Option<Box<DecoderCallback>>>,
    pub awaiting_decoder_idr: AtomicBool,
    pub video_frame_metadata_queue: Mutex<VecDeque<(Duration, VideoFrameMetadata)>>,
    pub max_prediction: RwLock<Duration>,
    pub thermal_monitor: Mutex<ThermalMonitor>,
}

fn set_hud_message(event_queue: &Mutex<VecDeque<ClientCoreEvent>>, message: &str) {
    let manual_target = crate::get_manual_server_address();
    let local_ip = manual_target
        .map(crate::sockets::resolve_local_ip_for)
        .unwrap_or_else(alvr_system_info::local_ip);
    let target_line = manual_target
        .map(|addr| format!("\nTarget PC: {}", crate::format_manual_server_addr(addr)))
        .unwrap_or_default();
    let message = format!(
        "ALVR v{}\nhostname: {}\nIP: {}{target_line}\n\n{message}",
        *ALVR_VERSION,
        Config::load().hostname,
        local_ip,
    );

    event_queue
        .lock()
        .push_back(ClientCoreEvent::UpdateHudMessage(message));
}

fn is_streaming(ctx: &ConnectionContext) -> bool {
    *ctx.state.read() == ConnectionState::Streaming
}

pub fn connection_lifecycle_loop(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) {
    dbg_connection!("connection_lifecycle_loop: Begin");

    set_hud_message(&event_queue, INITIAL_MESSAGE);

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if *lifecycle_state.read() == LifecycleState::Resumed {
            if let Err(e) = connection_pipeline(
                capabilities.clone(),
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&event_queue),
            ) {
                let message = format!("Connection error:\n{e}\nCheck the PC for more details");
                set_hud_message(&event_queue, &message);
                error!("Connection error: {e}");
            }
        } else {
            debug!("Skip try connection because the device is sleeping");
        }

        *ctx.state.write() = ConnectionState::Disconnected;
        ctx.disconnected_notif.notify_all();

        thread::sleep(CONNECTION_RETRY_INTERVAL);
    }

    dbg_connection!("connection_lifecycle_loop: End");
}

fn connection_pipeline(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    let (mut handshake_connection, server_ip) = {
        let _multicast_lock_guard = acquire_multicast_lock_guard();
        let config = Config::load();
        let mut announcer_socket = AnnouncerSocket::new(&config.hostname)
            .inspect_err(|e| warn!("Failed to initialize mDNS announcer: {e}"))
            .ok();
        let listener_socket =
            alvr_sockets::get_server_listener(HANDSHAKE_ACTION_TIMEOUT).to_con()?;

        if let Some(target_addr) = crate::get_manual_server_address() {
            let target_display = crate::format_manual_server_addr(target_addr);
            set_hud_message(
                &event_queue,
                &format!(
                    "Connecting to {target_display}...\n\
                    Open ALVR on your PC then click \"Trust\"\n\
                    next to the device entry"
                ),
            );
        }

        let mut last_direct_attempt = Instant::now() - DIRECT_CONNECT_RETRY_INTERVAL;

        loop {
            if *lifecycle_state.write() != LifecycleState::Resumed {
                return Ok(());
            }

            if let Some(target_addr) = crate::get_manual_server_address() {
                if let Err(e) =
                    crate::sockets::announce_unicast_mdns(target_addr.ip(), &config.hostname)
                {
                    debug!("Unicast mDNS announce to {target_addr} failed: {e}");
                }
                if let Some(announcer) = &mut announcer_socket {
                    announcer.announce().ok();
                }

                if last_direct_attempt.elapsed() >= DIRECT_CONNECT_RETRY_INTERVAL {
                    last_direct_attempt = Instant::now();
                    if let Ok((mut direct_conn, server_ip)) = HandshakeConnection::connect_direct(
                        DIRECT_CONNECT_TIMEOUT,
                        HANDSHAKE_ACTION_TIMEOUT,
                        target_addr,
                    ) && direct_conn.send(&config.hostname).is_ok()
                    {
                        match direct_conn.recv::<bool>(HANDSHAKE_ACTION_TIMEOUT) {
                            Ok(true) => {
                                set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                                break (direct_conn, server_ip);
                            }
                            Ok(false) => {
                                let target_display = crate::format_manual_server_addr(target_addr);
                                set_hud_message(
                                    &event_queue,
                                    &format!(
                                        "Connected to {target_display}!\n\
                                        Open ALVR on your PC then click \"Trust\"\n\
                                        next to the device entry"
                                    ),
                                );
                            }
                            Err(e) => {
                                debug!("Direct handshake with {target_addr} incomplete: {e}");
                            }
                        }
                    }
                }

                if let Ok(pair) = HandshakeConnection::connect_to(
                    SOCKET_INIT_RETRY_INTERVAL,
                    PeerType::SpecificServer(&listener_socket, target_addr.ip()),
                ) {
                    set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                    break pair;
                }
            } else {
                if let Some(announcer) = &mut announcer_socket {
                    announcer.announce().ok();
                }

                if let Ok(pair) = HandshakeConnection::connect_to(
                    SOCKET_INIT_RETRY_INTERVAL,
                    PeerType::Server(&listener_socket),
                ) {
                    set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                    break pair;
                }
            }
        }
    };

    let _wifi_lock_guard = acquire_wifi_lock_guard();

    let mut connection_state_lock = ctx.state.write();
    let disconnect_notif = Arc::new(Condvar::new());

    *connection_state_lock = ConnectionState::Connecting;

    // TODO: Don't fetch cpal sample rate, get directly from AAudio
    let microphone_sample_rate =
        alvr_audio::input_sample_rate(&alvr_audio::new_input(None).to_con()?).to_con()?;

    dbg_connection!("connection_pipeline: Send stream capabilities");
    handshake_connection
        .send(&ClientConnectionResult::ConnectionAccepted(Box::new(
            ConnectionAcceptedInfo {
                client_protocol_id: alvr_common::protocol_id_u64(),
                platform_string: capabilities.platform.to_string(),
                server_ip,
                streaming_capabilities: Some(
                    VideoStreamingCapabilities {
                        default_view_resolution: capabilities.default_view_resolution,
                        max_view_resolution: capabilities.max_view_resolution,
                        refresh_rates: capabilities.refresh_rates,
                        microphone_sample_rate,
                        foveated_encoding: capabilities.foveated_encoding,
                        encoder_high_profile: capabilities.encoder_high_profile,
                        encoder_10_bits: capabilities.encoder_10_bits,
                        encoder_av1: capabilities.encoder_av1,
                        prefer_10bit: capabilities.prefer_10bit,
                        preferred_encoding_gamma: capabilities.preferred_encoding_gamma,
                        prefer_hdr: capabilities.prefer_hdr,
                        ext_str: String::new(),
                    }
                    .with_ext(VideoStreamingCapabilitiesExt {}),
                ),
            },
        )))
        .to_con()?;
    let config_packet =
        handshake_connection.recv::<StreamConfigPacket>(HANDSHAKE_ACTION_TIMEOUT)?;
    dbg_connection!("connection_pipeline: stream config received");

    let stream_config = config_packet.to_stream_config().to_con()?;

    let settings = stream_config.settings.clone();
    let negotiated_config = stream_config.negotiated_config.clone();

    *ctx.max_prediction.write() = Duration::from_millis(settings.headset.max_prediction_ms);
    ctx.thermal_monitor.lock().reset();

    *ctx.statistics_manager.lock() = Some(StatisticsManager::new(
        settings.connection.statistics_history_size,
    ));

    dbg_connection!("connection_pipeline: Finishing handshake");
    let mut socket = match SocketConnection::from_server_connection(
        handshake_connection,
        SocketConnectionConfig {
            timeout: HANDSHAKE_ACTION_TIMEOUT,
            buffer_config: settings.connection.client_buffer_config,
            max_packet_size: settings.connection.packet_size as _,
            dscp: settings.connection.dscp,
        },
    ) {
        Ok(ServerConnectionResult::Connected(socket)) => socket,
        Ok(ServerConnectionResult::Restarting) => {
            info!("Server restarting");
            set_hud_message(&event_queue, SERVER_RESTART_MESSAGE);
            return Ok(());
        }
        Err(e) => {
            info!("Disconnected from server. Cause: {e}");
            set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
            return Ok(());
        }
    };

    info!("Stream starting");
    set_hud_message(&event_queue, STREAM_STARTING_MESSAGE);
    info!("Connected to server");

    let preferred_transports = settings.connection.preferred_stream_transports;

    let (log_channel_sender, log_channel_receiver) = mpsc::channel();

    // ---------- VIDEO STREAM ----------

    let video_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);

        ctx.video_frame_metadata_queue.lock().clear();
        *ctx.decoder_callback.lock() = None;
        ctx.awaiting_decoder_idr.store(true, Ordering::Release);
        let is_huawei = capabilities.platform.is_huawei();

        let mut video_receiver = socket.subscribe_to_stream::<VideoPacketHeader>(
            VIDEO,
            preferred_transports.video,
            MAX_UNREAD_PACKETS,
        );
        move || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_current_thread_priority(
                "video_receive_thread",
                alvr_system_info::AndroidThreadPriority::Display,
            );

            let mut stream_corrupted = true;
            let mut idr_request_cooldown = IdrRequestCooldown::new(IDR_REQUEST_COOLDOWN);
            let mut parse_error_tracker = VideoParseErrorTracker::default();
            while is_streaming(&ctx) {
                let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(data) => data,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(e)) => {
                        error!("Video receiver stopped: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        *ctx.state.write() = ConnectionState::Disconnecting;
                        ctx.disconnected_notif.notify_one();
                        return;
                    }
                };
                let (header, nal) = match data.get() {
                    Ok(packet) => {
                        parse_error_tracker.record_success();
                        packet
                    }
                    Err(e) => {
                        let should_disconnect = parse_error_tracker.record_error();
                        error!(
                            "Failed to parse reconstructed video packet ({}/{}): {e}",
                            parse_error_tracker.consecutive_errors(),
                            MAX_CONSECUTIVE_VIDEO_PARSE_ERRORS
                        );
                        if should_disconnect {
                            set_hud_message(&event_queue, VIDEO_PARSE_ERROR_MESSAGE);
                            *ctx.state.write() = ConnectionState::Disconnecting;
                            ctx.disconnected_notif.notify_one();
                            return;
                        }
                        continue;
                    }
                };

                if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                    stats.report_video_packet_received(header.timestamp);
                }

                // Wait until the video decoder has actually been created before submitting packets.
                // On reconnect, the server only re-sends DecoderConfig in response to RequestIdr,
                // so still request an IDR (rate-limited) while waiting for DecoderConfig.
                let mut decoder_cb_lock = ctx.decoder_callback.lock();
                if decoder_cb_lock.is_none() {
                    if idr_request_cooldown.should_request(Instant::now())
                        && let Some(sender) = &mut *ctx.control_sender.lock()
                    {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    continue;
                }

                let awaiting_first_idr = ctx.awaiting_decoder_idr.load(Ordering::Acquire);
                if header.is_idr {
                    stream_corrupted = false;
                } else if data.had_packet_loss() {
                    stream_corrupted = true;
                    if idr_request_cooldown.should_request(Instant::now())
                        && let Some(sender) = &mut *ctx.control_sender.lock()
                    {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Network dropped video packet");
                }

                // HiSilicon's OMX AVC decoder can stall permanently if fed orphan P-frames before
                // its first IDR (or after packet loss / saturation). Always gate on an IDR frame
                // after fresh decoder creation, and enforce IDR recovery on Huawei.
                let must_wait_for_idr = (awaiting_first_idr && !header.is_idr)
                    || (stream_corrupted
                        && (settings.connection.avoid_video_glitching || is_huawei));

                if !must_wait_for_idr {
                    // Metadata must be available before the decoder can return this frame.
                    {
                        let queue_mut = &mut *ctx.video_frame_metadata_queue.lock();
                        queue_mut.push_back((
                            header.timestamp,
                            VideoFrameMetadata {
                                view_params: header.global_view_params,
                                foveation_center_shifts: header.foveation_center_shifts,
                            },
                        ));

                        while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                            queue_mut.pop_front();
                        }
                    }

                    let submitted = decoder_cb_lock
                        .as_mut()
                        .is_some_and(|callback| callback(header.timestamp, nal));

                    if submitted {
                        if header.is_idr {
                            ctx.awaiting_decoder_idr.store(false, Ordering::Release);
                            idr_request_cooldown.reset();
                        }
                    } else {
                        stream_corrupted = true;
                        if idr_request_cooldown.should_request(Instant::now())
                            && let Some(sender) = &mut *ctx.control_sender.lock()
                        {
                            sender.send_header(&ClientControlPacket::RequestIdr).ok();
                        }
                        warn!("Dropped video packet. Reason: Decoder saturation")
                    }
                } else {
                    if idr_request_cooldown.should_request(Instant::now())
                        && let Some(sender) = &mut *ctx.control_sender.lock()
                    {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped video packet. Reason: Waiting for IDR frame")
                }
            }
        }
    });

    // ---------- GAME AUDIO STREAM ----------

    let game_audio_thread = if let Switch::Enabled(config) = settings.audio.game_audio {
        let device = alvr_audio::new_output(None).to_con()?;

        let mut game_audio_receiver =
            socket.subscribe_to_stream(AUDIO, preferred_transports.game_audio, MAX_UNREAD_PACKETS);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    alvr_common::show_err(audio::play_audio_loop(
                        || is_streaming(&ctx),
                        &device,
                        2,
                        negotiated_config.game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    ));
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- MICROPHONE STREAM ----------

    let microphone_thread = if matches!(settings.audio.microphone, Switch::Enabled(_)) {
        let device = alvr_audio::new_input(None).to_con()?;

        let microphone_sender = socket.request_stream(AUDIO, preferred_transports.microphone);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    let ctx = Arc::clone(&ctx);
                    match audio::record_audio_blocking(
                        Arc::new(move || is_streaming(&ctx)),
                        microphone_sender.clone(),
                        &device,
                        1,
                        false,
                    ) {
                        Ok(()) => break,
                        Err(e) => {
                            error!("Audio record error: {e}");

                            continue;
                        }
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- TRACKING STREAM ----------

    let tracking_sender = socket.request_stream(TRACKING, preferred_transports.tracking);
    *ctx.tracking_sender.lock() = Some(tracking_sender);

    // ---------- HAPTICS STREAM ----------

    let haptics_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);

        let mut haptics_receiver = socket.subscribe_to_stream::<Haptics>(
            HAPTICS,
            preferred_transports.haptics,
            MAX_UNREAD_PACKETS,
        );
        move || {
            while is_streaming(&ctx) {
                let data = match haptics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(haptics) = data.get_header() else {
                    return;
                };

                event_queue.lock().push_back(ClientCoreEvent::Haptics {
                    device_id: haptics.device_id,
                    duration: haptics.duration,
                    frequency: haptics.frequency,
                    amplitude: haptics.amplitude,
                });
            }
        }
    });

    // ---------- STATISTICS STREAM ----------

    let statistics_sender = socket.request_stream(STATISTICS, preferred_transports.statistics);
    *ctx.statistics_sender.lock() = Some(statistics_sender);

    // ---------- CONTROL SEND STREAM ----------

    let control_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);

        let control_sender = socket.request_stream(CONTROL, SocketTransport::Tcp);
        *ctx.control_sender.lock() = Some(control_sender);
        move || {
            let mut keepalive_deadline = Instant::now();

            #[cfg(target_os = "android")]
            let mut battery_deadline = Instant::now();

            while is_streaming(&ctx) && *lifecycle_state.read() == LifecycleState::Resumed {
                if let Ok(packet) = log_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT)
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                    && let Err(e) = sender.send_header(&packet)
                {
                    info!("Disconnected from server. Cause: {e:?}");
                    set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);

                    break;
                }

                if Instant::now() > keepalive_deadline
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                {
                    sender.send_header(&ClientControlPacket::KeepAlive).ok();

                    keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;
                }

                #[cfg(target_os = "android")]
                if Instant::now() > battery_deadline {
                    let (gauge_value, is_plugged) = alvr_system_info::get_battery_status();
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender
                            .send_header(&ClientControlPacket::Battery(crate::BatteryInfo {
                                device_id: *alvr_common::HEAD_ID,
                                gauge_value,
                                is_plugged,
                            }))
                            .ok();
                    }

                    if let Some(status) = alvr_system_info::get_thermal_status()
                        && let Some(alert) =
                            ctx.thermal_monitor.lock().record_android_status(status)
                    {
                        crate::thermal::emit_thermal_alert(&ctx.control_sender, alert);
                    }

                    battery_deadline = Instant::now() + Duration::from_secs(5);
                }
            }

            disconnect_notif.notify_one();
        }
    });

    // ---------- CONTROL RECEIVE STREAM ----------

    let mut control_receiver =
        socket.subscribe_to_stream(CONTROL, SocketTransport::Tcp, MAX_UNREAD_PACKETS);
    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        move || {
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while is_streaming(&ctx) {
                let maybe_packet = control_receiver.recv_header(STREAMING_RECV_TIMEOUT);

                match maybe_packet {
                    Ok(ServerControlPacket::DecoderConfig(config)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DecoderConfig {
                                codec: config.codec,
                                config_nal: config.config_buffer,
                            });
                    }
                    Ok(ServerControlPacket::Restarting) => {
                        info!("{SERVER_RESTART_MESSAGE}");
                        set_hud_message(&event_queue, SERVER_RESTART_MESSAGE);
                        disconnect_notif.notify_one();
                    }
                    Ok(ServerControlPacket::RealTimeConfig(config)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::RealTimeConfig(config));
                    }
                    Ok(ServerControlPacket::StartStream) => {
                        error!("Unexpected StartStream paceket");
                    }
                    Ok(ServerControlPacket::KeepAlive) => (),
                    Ok(
                        ServerControlPacket::Reserved(_) | ServerControlPacket::ReservedBuffer(_),
                    ) => {}
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("{CONNECTION_TIMEOUT_MESSAGE}");
                            set_hud_message(&event_queue, CONNECTION_TIMEOUT_MESSAGE);
                            disconnect_notif.notify_one();
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("{SERVER_DISCONNECTED_MESSAGE} Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        disconnect_notif.notify_one();
                    }
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }
        }
    });

    // ---------- SOCKET POLLERS ----------

    let (mut tcp_poller, maybe_udp_poller) = socket.into_pollers();
    let tcp_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        move || {
            #[cfg(target_os = "android")]
            alvr_system_info::set_current_thread_priority(
                "tcp_receive_thread",
                alvr_system_info::AndroidThreadPriority::Display,
            );

            while is_streaming(&ctx) {
                match tcp_poller.poll() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Disconnected from server. Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        disconnect_notif.notify_one();

                        return;
                    }
                }
            }
        }
    });
    let maybe_udp_receive_thread = maybe_udp_poller.map(|mut udp_poller| {
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                #[cfg(target_os = "android")]
                alvr_system_info::set_current_thread_priority(
                    "udp_receive_thread",
                    alvr_system_info::AndroidThreadPriority::Display,
                );

                while is_streaming(&ctx) {
                    match udp_poller.poll() {
                        Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                        Err(e) => warn!("UDP receive error: {e}"),
                    }
                }
            }
        })
    });

    if let Switch::Enabled(filter_level) = settings.extra.logging.client_log_report_level {
        *LOG_CHANNEL_SENDER.lock() = Some(LogMirrorData {
            sender: log_channel_sender,
            filter_level,
            debug_groups_config: settings.extra.logging.debug_groups,
        });
    }

    event_queue
        .lock()
        .push_back(ClientCoreEvent::StreamingStarted(Box::new(stream_config)));

    // Prompt the server to immediately send cached DecoderConfig + an IDR on reconnect.
    if let Some(sender) = &mut *ctx.control_sender.lock() {
        sender.send_header(&ClientControlPacket::RequestIdr).ok();
    }

    *connection_state_lock = ConnectionState::Streaming;

    dbg_connection!("connection_pipeline: Unlock streams");

    // Unlock CONNECTION_STATE and block thread
    wait_rwlock(&disconnect_notif, &mut connection_state_lock);

    *connection_state_lock = ConnectionState::Disconnecting;

    *ctx.control_sender.lock() = None;
    *ctx.tracking_sender.lock() = None;
    *ctx.statistics_sender.lock() = None;
    *ctx.decoder_callback.lock() = None;
    ctx.awaiting_decoder_idr.store(true, Ordering::Release);
    *LOG_CHANNEL_SENDER.lock() = None;

    event_queue
        .lock()
        .push_back(ClientCoreEvent::StreamingStopped);

    // Remove lock to allow threads to properly exit:
    drop(connection_state_lock);

    dbg_connection!("connection_pipeline: Destroying streams");

    video_receive_thread.join().ok();
    game_audio_thread.join().ok();
    microphone_thread.join().ok();
    haptics_receive_thread.join().ok();
    control_send_thread.join().ok();
    control_receive_thread.join().ok();
    tcp_receive_thread.join().ok();
    if let Some(thread) = maybe_udp_receive_thread {
        thread.join().ok();
    }

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ScopedLockGuard;
    use std::cell::RefCell;

    #[test]
    fn scoped_lock_guard_releases_on_normal_exit_and_early_error() {
        let events = RefCell::new(Vec::new());

        {
            let _multicast_guard = ScopedLockGuard::new(
                || events.borrow_mut().push("multicast:acquire"),
                || events.borrow_mut().push("multicast:release"),
            );
            events.borrow_mut().push("discovery");
        }

        fn run_failing_handshake(events: &RefCell<Vec<&'static str>>) -> Result<(), &'static str> {
            let _wifi_guard = ScopedLockGuard::new(
                || events.borrow_mut().push("wifi:acquire"),
                || events.borrow_mut().push("wifi:release"),
            );
            events.borrow_mut().push("handshake");
            Err("handshake failed")?;
            Ok(())
        }

        let result = run_failing_handshake(&events);

        assert_eq!(result, Err("handshake failed"));
        assert_eq!(
            *events.borrow(),
            vec![
                "multicast:acquire",
                "discovery",
                "multicast:release",
                "wifi:acquire",
                "handshake",
                "wifi:release",
            ]
        );
    }
}

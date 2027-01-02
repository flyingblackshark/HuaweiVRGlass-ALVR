#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
    sockets::AnnouncerSocket,
    statistics::StatisticsManager,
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
    ConnectionAcceptedInfo, DirectConnectRequest, DirectConnectResponse, HAPTICS, Haptics,
    STATISTICS, ServerControlPacket, StreamConfigPacket, TRACKING, TrackingData, VIDEO,
    VideoPacketHeader, VideoStreamingCapabilities, VideoStreamingCapabilitiesExt,
};
use alvr_session::{SocketTransport, settings_schema::Switch};
use alvr_sockets::{
    HandshakeConnection, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType, ServerConnectionResult,
    SocketConnection, SocketConnectionConfig, StreamSender,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr, TcpListener},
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
    "Connecting to PC...\n",
    "Ensure ALVR & SteamVR are running on your PC.",
);
const MISSING_SERVER_IP_MESSAGE: &str = concat!(
    "Server IP is not configured.\n",
    "Return to the phone launcher and enter the PC IP\n",
    "to pair this device, or connect via USB ADB.",
);
const SEARCHING_FOR_STREAMER_MESSAGE: &str = concat!(
    "Searching for streamer...\n",
    "Open ALVR on your PC then click \"Trust\"\n",
    "next to the device entry",
);
const PIN_REQUIRED_MESSAGE: &str = concat!(
    "This device is not paired with the PC yet.\n",
    "Return to the phone launcher to enter the 6-digit PIN\n",
    "and click \"Trust\" on your PC.",
);
const PENDING_TRUST_MESSAGE: &str = concat!(
    "PIN verified!\n",
    "Please click \"Trust\" in the popup on your PC ALVR Dashboard.",
);
const ALREADY_CONNECTED_MESSAGE: &str = concat!(
    "Server reports this device is already connected.\n",
    "Waiting for previous session to close...",
);
const SUCCESS_CONNECT_MESSAGE: &str = "Connected!\nStarting stream, please wait...";
const STREAM_STARTING_MESSAGE: &str = "The stream will begin soon\nPlease wait...";
const SERVER_RESTART_MESSAGE: &str = "The streamer is restarting\nPlease wait...";
const SERVER_DISCONNECTED_MESSAGE: &str = "The streamer has disconnected.";
const CONNECTION_TIMEOUT_MESSAGE: &str = "Connection timeout.";
const VIDEO_PARSE_ERROR_MESSAGE: &str =
    "Failed to parse video packet.\nPlease check streamer and client version compatibility.";

const PAIRING_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_ACCEPT_POLL_TIMEOUT: Duration = Duration::from_millis(200);
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const DIRECT_CONNECT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const PIN_REQUIRED_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const CONNECTION_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const IDR_REQUEST_COOLDOWN: Duration = Duration::from_millis(250);
const SLEEP_POLL_STEP: Duration = Duration::from_millis(100);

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

fn exchange_direct_request(
    target_addr: SocketAddr,
    request: &DirectConnectRequest,
) -> Result<DirectConnectResponse, String> {
    let (mut conn, _) =
        HandshakeConnection::connect_direct(PAIRING_PROBE_TIMEOUT, PAIRING_PROBE_TIMEOUT, target_addr)
            .map_err(|e| format!("无法连接电脑 {target_addr}：{e}"))?;
    conn.send(request)
        .map_err(|e| format!("发送配对请求失败：{e}"))?;
    conn.recv::<DirectConnectResponse>(PAIRING_PROBE_TIMEOUT)
        .map_err(|e| format!("读取电脑响应失败：{e}"))
}

pub fn check_direct_pairing_status(
    target_addr: SocketAddr,
    hostname: &str,
) -> Result<DirectConnectResponse, String> {
    exchange_direct_request(
        target_addr,
        &DirectConnectRequest::CheckStatus {
            hostname: hostname.trim().to_owned(),
        },
    )
}

pub fn submit_direct_pairing_pin(
    target_addr: SocketAddr,
    hostname: &str,
    display_name: &str,
    pin: &str,
) -> Result<DirectConnectResponse, String> {
    let normalized_pin = alvr_session::normalize_pairing_pin(pin)?;
    exchange_direct_request(
        target_addr,
        &DirectConnectRequest::Pair {
            hostname: hostname.trim().to_owned(),
            display_name: display_name.trim().to_owned(),
            pin: normalized_pin,
        },
    )
}

fn waiting_hud_message(is_huawei: bool) -> &'static str {
    if is_huawei {
        MISSING_SERVER_IP_MESSAGE
    } else {
        SEARCHING_FOR_STREAMER_MESSAGE
    }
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
        crate::get_client_hostname(),
        local_ip,
    );

    event_queue
        .lock()
        .push_back(ClientCoreEvent::UpdateHudMessage(message));
}

enum WaitOutcome {
    Accepted(HandshakeConnection, IpAddr),
    TimedOut,
    Paused,
}

fn wait_or_accept_inbound(
    lifecycle_state: &RwLock<LifecycleState>,
    listener_socket: Option<&TcpListener>,
    duration: Duration,
) -> WaitOutcome {
    let start = Instant::now();
    loop {
        if *lifecycle_state.read() != LifecycleState::Resumed {
            return WaitOutcome::Paused;
        }

        if let Some(listener) = listener_socket {
            match HandshakeConnection::connect_to(
                HANDSHAKE_ACTION_TIMEOUT,
                PeerType::Server(listener),
            ) {
                Ok((conn, server_ip)) => return WaitOutcome::Accepted(conn, server_ip),
                Err(ConnectionError::TryAgain(_)) => (),
                Err(e) => {
                    debug!("Inbound CLIENT_PORT accept failed: {e}");
                    let remaining = duration.saturating_sub(start.elapsed());
                    if !remaining.is_zero() {
                        thread::sleep(remaining.min(SLEEP_POLL_STEP));
                    }
                }
            }
        } else {
            let remaining = duration.saturating_sub(start.elapsed());
            if !remaining.is_zero() {
                thread::sleep(remaining.min(SLEEP_POLL_STEP));
            }
        }

        if start.elapsed() >= duration {
            return if *lifecycle_state.read() == LifecycleState::Resumed {
                WaitOutcome::TimedOut
            } else {
                WaitOutcome::Paused
            };
        }
    }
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
        let hostname = crate::get_client_hostname();
        let is_huawei = capabilities.platform.is_huawei();
        let listener_socket = alvr_sockets::get_server_listener(CLIENT_ACCEPT_POLL_TIMEOUT)
            .inspect_err(|e| warn!("Failed to bind CLIENT_PORT listener: {e}"))
            .ok();
        let mut announcer_socket: Option<AnnouncerSocket> = None;
        let mut announcer_init_failed = false;

        loop {
            if *lifecycle_state.read() != LifecycleState::Resumed {
                return Ok(());
            }

            let Some(target_addr) = crate::get_manual_server_address() else {
                if announcer_socket.is_none() && !announcer_init_failed {
                    match AnnouncerSocket::new(&hostname) {
                        Ok(announcer) => announcer_socket = Some(announcer),
                        Err(e) => {
                            warn!("Failed to initialize mDNS announcer: {e}");
                            announcer_init_failed = true;
                        }
                    }
                }
                if let Some(announcer) = &announcer_socket
                    && let Err(e) = announcer.announce()
                {
                    debug!("Failed to announce mDNS service: {e}");
                }

                set_hud_message(&event_queue, waiting_hud_message(is_huawei));
                match wait_or_accept_inbound(
                    &lifecycle_state,
                    listener_socket.as_ref(),
                    DIRECT_CONNECT_RETRY_INTERVAL,
                ) {
                    WaitOutcome::Accepted(conn, server_ip) => {
                        info!("Accepted inbound server connection from {server_ip}");
                        set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                        break (conn, server_ip);
                    }
                    WaitOutcome::Paused => return Ok(()),
                    WaitOutcome::TimedOut => continue,
                }
            };

            // Stop mDNS announcements while a manual server address is configured.
            announcer_socket = None;

            let target_display = crate::format_manual_server_addr(target_addr);
            set_hud_message(
                &event_queue,
                &format!(
                    "Connecting to {target_display}...\n\
                    Ensure ALVR & SteamVR are running on PC\n\
                    and TCP port {} is allowed.",
                    target_addr.port(),
                ),
            );

            let retry_interval = match HandshakeConnection::connect_direct(
                DIRECT_CONNECT_TIMEOUT,
                HANDSHAKE_ACTION_TIMEOUT,
                target_addr,
            ) {
                Ok((mut direct_conn, server_ip)) => {
                    let request = DirectConnectRequest::Connect {
                        hostname: hostname.clone(),
                    };
                    if let Err(e) = direct_conn.send(&request) {
                        debug!("Failed sending direct connect request to {target_addr}: {e}");
                        DIRECT_CONNECT_RETRY_INTERVAL
                    } else {
                        match direct_conn.recv::<DirectConnectResponse>(HANDSHAKE_ACTION_TIMEOUT) {
                            Ok(DirectConnectResponse::Accepted) => {
                                info!("Trusted direct connection accepted by {target_addr}");
                                set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                                break (direct_conn, server_ip);
                            }
                            Ok(DirectConnectResponse::PinRequired) => {
                                info!(
                                    "Device {hostname} is not paired with {target_addr}; waiting for phone launcher pairing"
                                );
                                set_hud_message(&event_queue, PIN_REQUIRED_MESSAGE);
                                PIN_REQUIRED_RETRY_INTERVAL
                            }
                            Ok(DirectConnectResponse::PendingTrust) => {
                                info!(
                                    "Device {hostname} is waiting for PC Trust confirmation on {target_addr}"
                                );
                                set_hud_message(&event_queue, PENDING_TRUST_MESSAGE);
                                DIRECT_CONNECT_RETRY_INTERVAL
                            }
                            Ok(DirectConnectResponse::AlreadyConnected) => {
                                info!(
                                    "Server {target_addr} reports client is already connected; retrying"
                                );
                                set_hud_message(&event_queue, ALREADY_CONNECTED_MESSAGE);
                                DIRECT_CONNECT_RETRY_INTERVAL
                            }
                            Ok(DirectConnectResponse::InvalidPin) => {
                                warn!(
                                    "Unexpected InvalidPin on trusted Connect from {target_addr}"
                                );
                                set_hud_message(&event_queue, PIN_REQUIRED_MESSAGE);
                                PIN_REQUIRED_RETRY_INTERVAL
                            }
                            Ok(DirectConnectResponse::InvalidRequest(reason)) => {
                                warn!("Direct connection rejected by {target_addr}: {reason}");
                                set_hud_message(
                                    &event_queue,
                                    &format!("Connection rejected:\n{reason}"),
                                );
                                PIN_REQUIRED_RETRY_INTERVAL
                            }
                            Err(e) => {
                                debug!("Direct handshake response from {target_addr} failed: {e}");
                                DIRECT_CONNECT_RETRY_INTERVAL
                            }
                        }
                    }
                }
                Err(e) => {
                    debug!("Direct TCP connect to {target_addr} failed: {e}");
                    DIRECT_CONNECT_RETRY_INTERVAL
                }
            };

            match wait_or_accept_inbound(&lifecycle_state, listener_socket.as_ref(), retry_interval)
            {
                WaitOutcome::Accepted(conn, server_ip) => {
                    info!("Accepted inbound server connection from {server_ip}");
                    set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                    break (conn, server_ip);
                }
                WaitOutcome::Paused => return Ok(()),
                WaitOutcome::TimedOut => (),
            }
        }
    };

    let mut connection_state_lock = ctx.state.write();
    let disconnect_notif = Arc::new(Condvar::new());

    *connection_state_lock = ConnectionState::Connecting;

    #[cfg(target_os = "android")]
    let microphone_sample_rate = audio::probe_input_sample_rate();
    #[cfg(not(target_os = "android"))]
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
            enable_udp: settings.connection.preferred_stream_transports.any_udp(),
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
                    || (stream_corrupted && (settings.connection.avoid_video_glitching || is_huawei));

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
        #[cfg(not(target_os = "android"))]
        let device = alvr_audio::new_output(None).to_con()?;

        let mut game_audio_receiver =
            socket.subscribe_to_stream(AUDIO, preferred_transports.game_audio, MAX_UNREAD_PACKETS);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    #[cfg(target_os = "android")]
                    let res = audio::play_audio_loop(
                        || is_streaming(&ctx),
                        2,
                        negotiated_config.game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    );
                    #[cfg(not(target_os = "android"))]
                    let res = audio::play_audio_loop(
                        || is_streaming(&ctx),
                        &device,
                        2,
                        negotiated_config.game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    );
                    alvr_common::show_err(res);
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- MICROPHONE STREAM ----------

    let microphone_thread = if matches!(settings.audio.microphone, Switch::Enabled(_)) {
        #[cfg(not(target_os = "android"))]
        let device = alvr_audio::new_input(None).to_con()?;

        let microphone_sender = socket.request_stream(AUDIO, preferred_transports.microphone);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    let ctx = Arc::clone(&ctx);
                    #[cfg(target_os = "android")]
                    let res = audio::record_audio_blocking(
                        Arc::new(move || is_streaming(&ctx)),
                        microphone_sender.clone(),
                        microphone_sample_rate,
                        1,
                        false,
                    );
                    #[cfg(not(target_os = "android"))]
                    let res = audio::record_audio_blocking(
                        Arc::new(move || is_streaming(&ctx)),
                        microphone_sender.clone(),
                        &device,
                        1,
                        false,
                    );
                    match res {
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
    use super::*;
    use std::net::{Ipv4Addr, TcpStream};

    #[test]
    fn waiting_hud_message_is_platform_specific() {
        let huawei_msg = waiting_hud_message(true);
        assert!(huawei_msg.contains("phone launcher"));

        let openxr_msg = waiting_hud_message(false);
        assert!(openxr_msg.contains("Trust"));
        assert!(!openxr_msg.contains("phone launcher"));
    }

    #[test]
    fn wait_or_accept_inbound_accepts_connection_on_listener() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let lifecycle_state = RwLock::new(LifecycleState::Resumed);

        let connector = thread::spawn(move || TcpStream::connect(addr).unwrap());

        let outcome =
            wait_or_accept_inbound(&lifecycle_state, Some(&listener), Duration::from_secs(1));
        let _client = connector.join().unwrap();

        match outcome {
            WaitOutcome::Accepted(_conn, peer_ip) => {
                assert_eq!(peer_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
            }
            WaitOutcome::TimedOut => panic!("expected inbound connection to be accepted"),
            WaitOutcome::Paused => panic!("unexpected pause outcome"),
        }
    }

    #[test]
    fn wait_or_accept_inbound_times_out_and_respects_pause() {
        let lifecycle_state = Arc::new(RwLock::new(LifecycleState::Resumed));

        // 1. Without a listener, wait_or_accept_inbound times out cleanly.
        let start = Instant::now();
        let outcome = wait_or_accept_inbound(&lifecycle_state, None, Duration::from_millis(120));
        assert!(matches!(outcome, WaitOutcome::TimedOut));
        assert!(start.elapsed() < Duration::from_millis(500));

        // 2. With a real timed listener (same SO_RCVTIMEO path as get_server_listener),
        // wait_or_accept_inbound times out cleanly without blocking forever.
        if let Ok(listener) = alvr_sockets::get_server_listener(Duration::from_millis(50)) {
            let start = Instant::now();
            let outcome = wait_or_accept_inbound(
                &lifecycle_state,
                Some(&listener),
                Duration::from_millis(120),
            );
            assert!(matches!(outcome, WaitOutcome::TimedOut));
            assert!(start.elapsed() < Duration::from_millis(500));
        }

        // 3. Pausing exits promptly without waiting for the full interval.
        let lifecycle_for_pause = Arc::clone(&lifecycle_state);
        let pauser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            *lifecycle_for_pause.write() = LifecycleState::Idle;
        });

        let start = Instant::now();
        let outcome = wait_or_accept_inbound(&lifecycle_state, None, Duration::from_secs(2));
        pauser.join().unwrap();
        assert!(matches!(outcome, WaitOutcome::Paused));
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}

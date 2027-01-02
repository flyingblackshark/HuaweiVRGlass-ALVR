#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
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
    HandshakeConnection, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, ServerConnectionResult,
    SocketConnection, SocketConnectionConfig, StreamSender,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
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
    "to pair this device.",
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct HudMessageKey {
    manual_target: Option<SocketAddr>,
    hostname: String,
    message: String,
}

#[derive(Default)]
struct HudMessageCache {
    last_key: Option<HudMessageKey>,
}

impl HudMessageCache {
    fn should_emit(
        &mut self,
        manual_target: Option<SocketAddr>,
        hostname: &str,
        message: &str,
    ) -> bool {
        if let Some(last) = &self.last_key
            && last.manual_target == manual_target
            && last.hostname == hostname
            && last.message == message
        {
            return false;
        }

        self.last_key = Some(HudMessageKey {
            manual_target,
            hostname: hostname.to_owned(),
            message: message.to_owned(),
        });
        true
    }

    fn reset(&mut self) {
        self.last_key = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectConnectWaitingStatus {
    PinRequired,
    PendingTrust,
    AlreadyConnected,
    InvalidPin,
    InvalidRequest,
}

#[derive(Default)]
struct DirectConnectRetryHudState {
    last_target: Option<SocketAddr>,
    waiting_status: Option<DirectConnectWaitingStatus>,
}

impl DirectConnectRetryHudState {
    fn should_show_connecting(&self, target_addr: SocketAddr) -> bool {
        self.last_target != Some(target_addr) || self.waiting_status.is_none()
    }

    fn record_attempt(&mut self, target_addr: SocketAddr) {
        if self.last_target != Some(target_addr) {
            self.last_target = Some(target_addr);
            self.waiting_status = None;
        }
    }

    fn record_waiting_status(
        &mut self,
        target_addr: SocketAddr,
        status: DirectConnectWaitingStatus,
    ) {
        self.last_target = Some(target_addr);
        self.waiting_status = Some(status);
    }

    fn record_transport_error(&mut self) {
        self.waiting_status = None;
    }

    fn record_missing_target(&mut self) {
        self.last_target = None;
        self.waiting_status = None;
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
    hud_message_cache: Mutex<HudMessageCache>,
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

fn set_hud_message_with_resolver<F>(
    ctx: &ConnectionContext,
    event_queue: &Mutex<VecDeque<ClientCoreEvent>>,
    manual_target: Option<SocketAddr>,
    hostname: &str,
    message: &str,
    resolve_local_ip: F,
) -> bool
where
    F: FnOnce(Option<SocketAddr>) -> IpAddr,
{
    if !ctx
        .hud_message_cache
        .lock()
        .should_emit(manual_target, hostname, message)
    {
        return false;
    }

    let local_ip = resolve_local_ip(manual_target);
    let target_line = manual_target
        .map(|addr| format!("\nTarget PC: {}", crate::format_manual_server_addr(addr)))
        .unwrap_or_else(|| "\nTarget PC: Not set".to_owned());
    let message = format!(
        "ALVR v{}\nhostname: {}\nIP: {}{target_line}\n\n{message}",
        *ALVR_VERSION, hostname, local_ip,
    );

    event_queue
        .lock()
        .push_back(ClientCoreEvent::UpdateHudMessage(message));
    true
}

fn set_hud_message(
    ctx: &ConnectionContext,
    event_queue: &Mutex<VecDeque<ClientCoreEvent>>,
    message: &str,
) {
    let manual_target = crate::get_manual_server_address();
    let hostname = crate::get_client_hostname();
    set_hud_message_with_resolver(
        ctx,
        event_queue,
        manual_target,
        &hostname,
        message,
        |target| {
            target
                .map(crate::sockets::resolve_local_ip_for)
                .unwrap_or_else(alvr_system_info::local_ip)
        },
    );
}

fn sleep_while_resumed(lifecycle_state: &RwLock<LifecycleState>, duration: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < duration {
        if *lifecycle_state.read() != LifecycleState::Resumed {
            return false;
        }
        let remaining = duration.saturating_sub(start.elapsed());
        thread::sleep(remaining.min(SLEEP_POLL_STEP));
    }
    *lifecycle_state.read() == LifecycleState::Resumed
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

    set_hud_message(&ctx, &event_queue, INITIAL_MESSAGE);

    let mut was_sleeping = false;
    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if *lifecycle_state.read() == LifecycleState::Resumed {
            if was_sleeping {
                ctx.hud_message_cache.lock().reset();
                was_sleeping = false;
            }
            if let Err(e) = connection_pipeline(
                capabilities.clone(),
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&event_queue),
            ) {
                let message = format!("Connection error:\n{e}\nCheck the PC for more details");
                set_hud_message(&ctx, &event_queue, &message);
                error!("Connection error: {e}");
            }
        } else {
            was_sleeping = true;
            ctx.hud_message_cache.lock().reset();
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
    ctx.hud_message_cache.lock().reset();

    let (mut handshake_connection, server_ip) = {
        let hostname = crate::get_client_hostname();
        let mut retry_hud_state = DirectConnectRetryHudState::default();

        loop {
            if *lifecycle_state.read() != LifecycleState::Resumed {
                return Ok(());
            }

            let Some(target_addr) = crate::get_manual_server_address() else {
                retry_hud_state.record_missing_target();
                set_hud_message(&ctx, &event_queue, MISSING_SERVER_IP_MESSAGE);
                if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL) {
                    return Ok(());
                }
                continue;
            };

            if retry_hud_state.should_show_connecting(target_addr) {
                let target_display = crate::format_manual_server_addr(target_addr);
                set_hud_message(
                    &ctx,
                    &event_queue,
                    &format!(
                        "Connecting to {target_display}...\n\
                        Ensure ALVR & SteamVR are running on PC\n\
                        and TCP port {} is allowed.",
                        target_addr.port(),
                    ),
                );
            }
            retry_hud_state.record_attempt(target_addr);

            match HandshakeConnection::connect_direct(
                DIRECT_CONNECT_TIMEOUT,
                HANDSHAKE_ACTION_TIMEOUT,
                target_addr,
            ) {
                Ok((mut direct_conn, server_ip)) => {
                    let request = DirectConnectRequest::Connect {
                        hostname: hostname.clone(),
                    };
                    if let Err(e) = direct_conn.send(&request) {
                        retry_hud_state.record_transport_error();
                        debug!("Failed sending direct connect request to {target_addr}: {e}");
                        if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL) {
                            return Ok(());
                        }
                        continue;
                    }

                    match direct_conn.recv::<DirectConnectResponse>(HANDSHAKE_ACTION_TIMEOUT) {
                        Ok(DirectConnectResponse::Accepted) => {
                            info!("Trusted direct connection accepted by {target_addr}");
                            set_hud_message(&ctx, &event_queue, SUCCESS_CONNECT_MESSAGE);
                            break (direct_conn, server_ip);
                        }
                        Ok(DirectConnectResponse::PinRequired) => {
                            info!(
                                "Device {hostname} is not paired with {target_addr}; waiting for phone launcher pairing"
                            );
                            retry_hud_state.record_waiting_status(
                                target_addr,
                                DirectConnectWaitingStatus::PinRequired,
                            );
                            set_hud_message(&ctx, &event_queue, PIN_REQUIRED_MESSAGE);
                            if !sleep_while_resumed(&lifecycle_state, PIN_REQUIRED_RETRY_INTERVAL) {
                                return Ok(());
                            }
                        }
                        Ok(DirectConnectResponse::PendingTrust) => {
                            info!(
                                "Device {hostname} is waiting for PC Trust confirmation on {target_addr}"
                            );
                            retry_hud_state.record_waiting_status(
                                target_addr,
                                DirectConnectWaitingStatus::PendingTrust,
                            );
                            set_hud_message(&ctx, &event_queue, PENDING_TRUST_MESSAGE);
                            if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL)
                            {
                                return Ok(());
                            }
                        }
                        Ok(DirectConnectResponse::AlreadyConnected) => {
                            info!(
                                "Server {target_addr} reports client is already connected; retrying"
                            );
                            retry_hud_state.record_waiting_status(
                                target_addr,
                                DirectConnectWaitingStatus::AlreadyConnected,
                            );
                            set_hud_message(&ctx, &event_queue, ALREADY_CONNECTED_MESSAGE);
                            if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL)
                            {
                                return Ok(());
                            }
                        }
                        Ok(DirectConnectResponse::InvalidPin) => {
                            warn!("Unexpected InvalidPin on trusted Connect from {target_addr}");
                            retry_hud_state.record_waiting_status(
                                target_addr,
                                DirectConnectWaitingStatus::InvalidPin,
                            );
                            set_hud_message(&ctx, &event_queue, PIN_REQUIRED_MESSAGE);
                            if !sleep_while_resumed(&lifecycle_state, PIN_REQUIRED_RETRY_INTERVAL) {
                                return Ok(());
                            }
                        }
                        Ok(DirectConnectResponse::InvalidRequest(reason)) => {
                            warn!("Direct connection rejected by {target_addr}: {reason}");
                            retry_hud_state.record_waiting_status(
                                target_addr,
                                DirectConnectWaitingStatus::InvalidRequest,
                            );
                            set_hud_message(
                                &ctx,
                                &event_queue,
                                &format!("Connection rejected:\n{reason}"),
                            );
                            if !sleep_while_resumed(&lifecycle_state, PIN_REQUIRED_RETRY_INTERVAL) {
                                return Ok(());
                            }
                        }
                        Err(e) => {
                            retry_hud_state.record_transport_error();
                            debug!("Direct handshake response from {target_addr} failed: {e}");
                            if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL)
                            {
                                return Ok(());
                            }
                        }
                    }
                }
                Err(e) => {
                    retry_hud_state.record_transport_error();
                    debug!("Direct TCP connect to {target_addr} failed: {e}");
                    if !sleep_while_resumed(&lifecycle_state, DIRECT_CONNECT_RETRY_INTERVAL) {
                        return Ok(());
                    }
                }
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
            set_hud_message(&ctx, &event_queue, SERVER_RESTART_MESSAGE);
            return Ok(());
        }
        Err(e) => {
            info!("Disconnected from server. Cause: {e}");
            set_hud_message(&ctx, &event_queue, SERVER_DISCONNECTED_MESSAGE);
            return Ok(());
        }
    };

    info!("Stream starting");
    set_hud_message(&ctx, &event_queue, STREAM_STARTING_MESSAGE);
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
                        set_hud_message(&ctx, &event_queue, SERVER_DISCONNECTED_MESSAGE);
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
                            set_hud_message(&ctx, &event_queue, VIDEO_PARSE_ERROR_MESSAGE);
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
                    set_hud_message(&ctx, &event_queue, SERVER_DISCONNECTED_MESSAGE);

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
                        set_hud_message(&ctx, &event_queue, SERVER_RESTART_MESSAGE);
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
                            set_hud_message(&ctx, &event_queue, CONNECTION_TIMEOUT_MESSAGE);
                            disconnect_notif.notify_one();
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("{SERVER_DISCONNECTED_MESSAGE} Cause: {e}");
                        set_hud_message(&ctx, &event_queue, SERVER_DISCONNECTED_MESSAGE);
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
                        set_hud_message(&ctx, &event_queue, SERVER_DISCONNECTED_MESSAGE);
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
    use std::net::Ipv4Addr;

    fn test_addr(last_octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, last_octet)), 9943)
    }

    fn drain_hud_messages(event_queue: &Mutex<VecDeque<ClientCoreEvent>>) -> Vec<String> {
        let mut queue = event_queue.lock();
        let mut messages = Vec::new();
        while let Some(event) = queue.pop_front() {
            if let ClientCoreEvent::UpdateHudMessage(message) = event {
                messages.push(message);
            }
        }
        messages
    }

    #[test]
    fn hud_deduplication_skips_probe_and_event_for_identical_key() {
        let ctx = ConnectionContext::default();
        let event_queue = Mutex::new(VecDeque::new());
        let target = Some(test_addr(10));
        let mut probe_count = 0;
        let resolver = |_| {
            probe_count += 1;
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
        };

        assert!(set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            target,
            "huawei.client",
            PENDING_TRUST_MESSAGE,
            &mut { resolver },
        ));
        assert!(!set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            target,
            "huawei.client",
            PENDING_TRUST_MESSAGE,
            |_| {
                probe_count += 1;
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
            },
        ));
        assert_eq!(probe_count, 1);
        assert_eq!(drain_hud_messages(&event_queue).len(), 1);

        // Changing target, hostname, or message triggers a new probe and HUD event.
        assert!(set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(test_addr(11)),
            "huawei.client",
            PENDING_TRUST_MESSAGE,
            |_| {
                probe_count += 1;
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
            },
        ));
        assert!(set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(test_addr(11)),
            "huawei-2.client",
            PENDING_TRUST_MESSAGE,
            |_| {
                probe_count += 1;
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
            },
        ));
        assert!(set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(test_addr(11)),
            "huawei-2.client",
            PIN_REQUIRED_MESSAGE,
            |_| {
                probe_count += 1;
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
            },
        ));
        assert_eq!(probe_count, 4);
        assert_eq!(drain_hud_messages(&event_queue).len(), 3);

        // Resetting the cache (e.g., on sleep/resume or new pipeline run) forces re-emission.
        ctx.hud_message_cache.lock().reset();
        assert!(set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(test_addr(11)),
            "huawei-2.client",
            PIN_REQUIRED_MESSAGE,
            |_| {
                probe_count += 1;
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
            },
        ));
        assert_eq!(probe_count, 5);
        assert_eq!(drain_hud_messages(&event_queue).len(), 1);
    }

    #[test]
    fn repeated_waiting_states_emit_single_hud_update_without_connecting_overwrite() {
        let statuses = [
            (
                DirectConnectWaitingStatus::PendingTrust,
                PENDING_TRUST_MESSAGE,
            ),
            (
                DirectConnectWaitingStatus::PinRequired,
                PIN_REQUIRED_MESSAGE,
            ),
            (
                DirectConnectWaitingStatus::AlreadyConnected,
                ALREADY_CONNECTED_MESSAGE,
            ),
            (DirectConnectWaitingStatus::InvalidPin, PIN_REQUIRED_MESSAGE),
            (
                DirectConnectWaitingStatus::InvalidRequest,
                "Connection rejected:\nunsupported client",
            ),
        ];

        for (status, status_message) in statuses {
            let ctx = ConnectionContext::default();
            let event_queue = Mutex::new(VecDeque::new());
            let mut retry_state = DirectConnectRetryHudState::default();
            let target = test_addr(42);
            let mut probe_count = 0;

            // First attempt emits "Connecting to ..." and then the waiting status.
            assert!(retry_state.should_show_connecting(target));
            set_hud_message_with_resolver(
                &ctx,
                &event_queue,
                Some(target),
                "huawei.client",
                "Connecting to 192.168.1.42...",
                |_| {
                    probe_count += 1;
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
                },
            );
            retry_state.record_attempt(target);
            retry_state.record_waiting_status(target, status);
            set_hud_message_with_resolver(
                &ctx,
                &event_queue,
                Some(target),
                "huawei.client",
                status_message,
                |_| {
                    probe_count += 1;
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
                },
            );
            assert_eq!(drain_hud_messages(&event_queue).len(), 2);
            assert_eq!(probe_count, 2);

            // Subsequent retries with the same waiting status skip "Connecting to ..." and emit no new HUD updates.
            for _ in 0..3 {
                assert!(!retry_state.should_show_connecting(target));
                retry_state.record_attempt(target);
                retry_state.record_waiting_status(target, status);
                set_hud_message_with_resolver(
                    &ctx,
                    &event_queue,
                    Some(target),
                    "huawei.client",
                    status_message,
                    |_| {
                        probe_count += 1;
                        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
                    },
                );
            }
            assert!(drain_hud_messages(&event_queue).is_empty());
            assert_eq!(probe_count, 2);
        }
    }

    #[test]
    fn target_change_or_transport_error_restores_connecting_message() {
        let ctx = ConnectionContext::default();
        let event_queue = Mutex::new(VecDeque::new());
        let mut retry_state = DirectConnectRetryHudState::default();
        let target_a = test_addr(42);
        let target_b = test_addr(43);

        // Initial waiting state on target A.
        assert!(retry_state.should_show_connecting(target_a));
        retry_state.record_attempt(target_a);
        retry_state.record_waiting_status(target_a, DirectConnectWaitingStatus::PendingTrust);
        set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(target_a),
            "huawei.client",
            PENDING_TRUST_MESSAGE,
            |_| IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
        );
        assert_eq!(drain_hud_messages(&event_queue).len(), 1);
        assert!(!retry_state.should_show_connecting(target_a));

        // Target change restores "Connecting to ...".
        assert!(retry_state.should_show_connecting(target_b));
        set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(target_b),
            "huawei.client",
            "Connecting to 192.168.1.43...",
            |_| IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
        );
        retry_state.record_attempt(target_b);
        retry_state.record_waiting_status(target_b, DirectConnectWaitingStatus::PinRequired);
        set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(target_b),
            "huawei.client",
            PIN_REQUIRED_MESSAGE,
            |_| IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
        );
        let messages = drain_hud_messages(&event_queue);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("Connecting to 192.168.1.43..."));
        assert!(messages[1].contains(PIN_REQUIRED_MESSAGE));
        assert!(!retry_state.should_show_connecting(target_b));

        // Transport error clears waiting state so the next retry restores "Connecting to ...".
        retry_state.record_transport_error();
        assert!(retry_state.should_show_connecting(target_b));
        set_hud_message_with_resolver(
            &ctx,
            &event_queue,
            Some(target_b),
            "huawei.client",
            "Connecting to 192.168.1.43...",
            |_| IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
        );
        let messages = drain_hud_messages(&event_queue);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("Connecting to 192.168.1.43..."));

        // Clearing target also resets state so re-entering the same target shows "Connecting to ...".
        retry_state.record_waiting_status(target_b, DirectConnectWaitingStatus::AlreadyConnected);
        assert!(!retry_state.should_show_connecting(target_b));
        retry_state.record_missing_target();
        assert!(retry_state.should_show_connecting(target_b));
    }
}

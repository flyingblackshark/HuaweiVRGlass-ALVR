use crate::{
    ConnectionContext, FILESYSTEM_LAYOUT, SESSION_MANAGER, ServerCoreEvent,
    ServerNegotiatedStreamingConfig,
    bitrate::BitrateManager,
    input_mapping::ButtonMappingManager,
    sockets::WelcomeSocket,
    statistics::StatisticsManager,
    tracking::{self, TrackingManager},
};
use alvr_adb::{WiredConnection, WiredConnectionStatus};
use alvr_common::{
    AlvrFoveatedEncodingParams, AnyhowToCon, BUTTON_INFO, CONTROLLER_PROFILE_INFO, ConResult,
    ConnectionError, ConnectionState, LifecycleState, QUEST_CONTROLLER_PROFILE_PATH, con_bail,
    dbg_connection, debug, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::{Condvar, Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use alvr_events::{AdbEvent, ButtonEvent, EventType};
use alvr_packets::{
    AUDIO, CONTROL, ClientConnectionResult, ClientConnectionsAction, ClientControlPacket,
    ClientNegotiatedStreamingConfig, ClientStatistics, DirectConnectRequest, DirectConnectResponse,
    HAPTICS, NegotiatedStreamingConfigExt, RealTimeConfig, STATISTICS, ServerControlPacket,
    StreamConfigPacket, TRACKING, ThermalStatePayload, VIDEO, VideoPacketHeader,
};
use alvr_session::{
    BodyTrackingSinkConfig, CodecType, ControllersEmulationMode, FrameSize, H264Profile, Settings,
    SocketTransport, SteamvrHmdInitConfig,
};
use alvr_sockets::{
    CLIENT_PORT, DIRECT_CONNECT_MAX_FRAME_SIZE, HandshakeConnection, KEEPALIVE_INTERVAL,
    KEEPALIVE_TIMEOUT, SocketConnection, SocketConnectionConfig, WIRED_CLIENT_HOSTNAME,
};
use std::{
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr},
    process::Command,
    sync::{Arc, mpsc::RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const RETRY_CONNECT_MIN_INTERVAL: Duration = Duration::from_secs(1);
const DIRECT_ACCEPT_POLL_TIMEOUT: Duration = Duration::from_millis(200);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
pub const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const REAL_TIME_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream

const MAX_DIRECT_CONNECT_WORKERS: usize = 8;
const MAX_DIRECT_HOSTNAME_LEN: usize = 255;
const MAX_DIRECT_DISPLAY_NAME_LEN: usize = 128;
const MAX_DIRECT_PIN_LEN: usize = 32;

const PIN_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const PIN_MAX_FAILURES_PER_IP: u32 = 5;
const PIN_IP_COOLDOWN: Duration = Duration::from_secs(60);
const PIN_MAX_GLOBAL_FAILURES: u32 = 20;
const PIN_GLOBAL_COOLDOWN: Duration = Duration::from_secs(30);
const PIN_MAX_TRACKED_IPS: usize = 256;

pub struct VideoPacket {
    pub header: VideoPacketHeader,
    pub payload: Vec<u8>,
}

fn align32(value: f32) -> u32 {
    ((value / 32.).floor() * 32.) as u32
}

fn is_streaming(client_hostname: &str) -> bool {
    SESSION_MANAGER
        .read()
        .client_list()
        .get(client_hostname)
        .is_some_and(|c| c.connection_state == ConnectionState::Streaming)
}

pub fn align_foveation_center_shift(center_shift: f32, edge_size: f32, edge_ratio: f32) -> f32 {
    if !center_shift.is_finite()
        || !edge_size.is_finite()
        || !edge_ratio.is_finite()
        || edge_size <= 0.0
        || edge_ratio <= 0.0
    {
        return 0.0;
    }

    let step = edge_ratio * 2.0 / edge_size;
    if !step.is_finite() || step >= 1.0 {
        return 0.0;
    }

    // Reserve one alignment step on each edge to avoid singular inverse coefficients.
    // Do not replace this with division by `step`: f32 rounding can change the ceiling.
    let aligned =
        (center_shift * edge_size / (edge_ratio * 2.0)).ceil() * (edge_ratio * 2.0) / edge_size;

    aligned.clamp(-1.0 + step, 1.0 - step)
}

pub fn compute_restart_settings_hash(
    steamvr_hmd_init_config: &SteamvrHmdInitConfig,
    settings: &Settings,
) -> u64 {
    let mut controller_is_tracker = false;
    let mut controller_profile = 0;
    let mut use_separate_hand_trackers = false;
    let controllers_enabled = if let Switch::Enabled(config) = &settings.headset.controllers {
        controller_is_tracker =
            matches!(config.emulation_mode, ControllersEmulationMode::ViveTracker);
        controller_profile = match config.emulation_mode {
            ControllersEmulationMode::RiftSTouch => 0,
            ControllersEmulationMode::Quest1Touch => 1,
            ControllersEmulationMode::Quest2Touch => 2,
            ControllersEmulationMode::Quest3Plus => 3,
            ControllersEmulationMode::QuestPro => 4,
            ControllersEmulationMode::Pico4 => 10,
            ControllersEmulationMode::ValveIndex => 20,
            ControllersEmulationMode::ViveWand => 40,
            ControllersEmulationMode::ViveTracker => 41,
            ControllersEmulationMode::PSVR2Sense => 60,
            ControllersEmulationMode::Custom { .. } => 500,
        };
        use_separate_hand_trackers = config
            .hand_skeleton
            .as_option()
            .is_some_and(|c| c.steamvr_input_2_0);
        true
    } else {
        false
    };

    let body_tracking_vive_enabled =
        if let Switch::Enabled(config) = &settings.headset.body_tracking {
            matches!(config.sink, BodyTrackingSinkConfig::FakeViveTracker)
        } else if let Switch::Enabled(config) = &settings.headset.multimodal_tracking {
            config.detached_controllers_steamvr_sink
        } else {
            false
        };

    let body_tracking_has_legs = settings
        .headset
        .body_tracking
        .as_option()
        .map(|c| c.sources.meta.prefer_full_body)
        .unwrap_or(false);

    let mut foveation_eye_tracking = false;
    let mut foveation_center_size_x = 0.0_f32;
    let mut foveation_center_size_y = 0.0_f32;
    let mut foveation_center_shift_x = 0.0_f32;
    let mut foveation_center_shift_y = 0.0_f32;
    let mut foveation_edge_ratio_x = 0.0_f32;
    let mut foveation_edge_ratio_y = 0.0_f32;
    let enable_foveated_encoding =
        if let Switch::Enabled(config) = &settings.video.foveated_encoding {
            foveation_eye_tracking = settings
                .headset
                .face_tracking
                .as_option()
                .is_some_and(|config| config.sink.eye_tracked_foveated_encoding);
            [foveation_center_size_x, foveation_center_size_y] = config.center_size;
            [foveation_center_shift_x, foveation_center_shift_y] = config.center_shift;
            [foveation_edge_ratio_x, foveation_edge_ratio_y] = config.edge_ratio;
            true
        } else {
            false
        };

    let mut brightness = 0.0_f32;
    let mut contrast = 0.0_f32;
    let mut saturation = 0.0_f32;
    let mut gamma = 0.0_f32;
    let mut sharpening = 0.0_f32;
    let enable_color_correction = if let Switch::Enabled(config) = &settings.video.color_correction
    {
        brightness = config.brightness;
        contrast = config.contrast;
        saturation = config.saturation;
        gamma = config.gamma;
        sharpening = config.sharpening;
        true
    } else {
        false
    };

    let nvenc = &settings.video.encoder_config.nvenc;
    let amf = &settings.video.encoder_config.amf;
    let hdr = &settings.video.encoder_config.hdr;
    let enc = &settings.video.encoder_config;
    let dbg = &settings.extra.logging.debug_groups;

    let mut h = DefaultHasher::new();

    // Negotiated fields (persisted in SteamvrHmdInitConfig)
    steamvr_hmd_init_config.eye_resolution_width.hash(&mut h);
    steamvr_hmd_init_config.eye_resolution_height.hash(&mut h);
    steamvr_hmd_init_config
        .target_eye_resolution_width
        .hash(&mut h);
    steamvr_hmd_init_config
        .target_eye_resolution_height
        .hash(&mut h);
    steamvr_hmd_init_config.refresh_rate.hash(&mut h);
    // Pre-init settings fields (read directly from settings)
    settings.video.adapter_index.hash(&mut h);
    settings.headset.tracking_ref_only.hash(&mut h);
    settings.headset.enable_vive_tracker_proxy.hash(&mut h);
    settings.extra.patches.linux_async_compute.hash(&mut h);
    settings.extra.patches.linux_async_reprojection.hash(&mut h);
    // Encoder / codec
    (settings.video.preferred_codec as u8).hash(&mut h);
    (enc.h264_profile as u32).hash(&mut h);
    (enc.rate_control_mode as u32).hash(&mut h);
    enc.filler_data.hash(&mut h);
    (enc.entropy_coding as u32).hash(&mut h);
    (enc.quality_preset as u32).hash(&mut h);
    enc.enable_vbaq.hash(&mut h);
    enc.use_10bit.hash(&mut h);
    enc.encoding_gamma.map(f32::to_bits).hash(&mut h);
    enc.software.force_software_encoding.hash(&mut h);
    enc.software.thread_count.hash(&mut h);
    // HDR
    hdr.enable.hash(&mut h);
    hdr.force_hdr_srgb_correction.hash(&mut h);
    hdr.clamp_hdr_extended_range.hash(&mut h);
    // AMF
    amf.enable_pre_analysis.hash(&mut h);
    amf.enable_hmqb.hash(&mut h);
    amf.use_preproc.hash(&mut h);
    amf.preproc_sigma.hash(&mut h);
    amf.preproc_tor.hash(&mut h);
    // NVENC
    (nvenc.quality_preset as u32).hash(&mut h);
    (nvenc.tuning_preset as u32).hash(&mut h);
    (nvenc.multi_pass as u32).hash(&mut h);
    (nvenc.adaptive_quantization_mode as u32).hash(&mut h);
    nvenc.low_delay_key_frame_scale.hash(&mut h);
    nvenc.refresh_rate.hash(&mut h);
    nvenc.enable_intra_refresh.hash(&mut h);
    nvenc.intra_refresh_period.hash(&mut h);
    nvenc.intra_refresh_count.hash(&mut h);
    nvenc.max_num_ref_frames.hash(&mut h);
    nvenc.gop_length.hash(&mut h);
    nvenc.p_frame_strategy.hash(&mut h);
    nvenc.rate_control_mode.hash(&mut h);
    nvenc.rc_buffer_size.hash(&mut h);
    nvenc.rc_initial_delay.hash(&mut h);
    nvenc.rc_max_bitrate.hash(&mut h);
    nvenc.rc_average_bitrate.hash(&mut h);
    nvenc.enable_weighted_prediction.hash(&mut h);
    // Foveated encoding
    enable_foveated_encoding.hash(&mut h);
    foveation_eye_tracking.hash(&mut h);
    foveation_center_size_x.to_bits().hash(&mut h);
    foveation_center_size_y.to_bits().hash(&mut h);
    foveation_center_shift_x.to_bits().hash(&mut h);
    foveation_center_shift_y.to_bits().hash(&mut h);
    foveation_edge_ratio_x.to_bits().hash(&mut h);
    foveation_edge_ratio_y.to_bits().hash(&mut h);
    // Color correction
    enable_color_correction.hash(&mut h);
    brightness.to_bits().hash(&mut h);
    contrast.to_bits().hash(&mut h);
    saturation.to_bits().hash(&mut h);
    gamma.to_bits().hash(&mut h);
    sharpening.to_bits().hash(&mut h);
    // Controllers
    controllers_enabled.hash(&mut h);
    controller_is_tracker.hash(&mut h);
    controller_profile.hash(&mut h);
    use_separate_hand_trackers.hash(&mut h);
    // Body tracking
    body_tracking_vive_enabled.hash(&mut h);
    body_tracking_has_legs.hash(&mut h);
    // Misc
    settings.connection.minimum_idr_interval_ms.hash(&mut h);
    settings.extra.capture.capture_frame_dir.hash(&mut h);
    settings.video.bitrate.image_corruption_fix.hash(&mut h);
    // Debug groups
    dbg.server_impl.hash(&mut h);
    dbg.client_impl.hash(&mut h);
    dbg.server_core.hash(&mut h);
    dbg.client_core.hash(&mut h);
    dbg.connection.hash(&mut h);
    dbg.sockets.hash(&mut h);
    dbg.server_gfx.hash(&mut h);
    dbg.client_gfx.hash(&mut h);
    dbg.encoder.hash(&mut h);
    dbg.decoder.hash(&mut h);

    h.finish()
}

// Accept direct IP + PIN client connections on SERVER_PORT and optionally handle wired / manual / mDNS clients
pub fn discovery_loop(ctx: Arc<ConnectionContext>, lifecycle_state: Arc<RwLock<LifecycleState>>) {
    dbg_connection!("discovery_loop: Begin");

    let welcome_socket = WelcomeSocket::new()
        .inspect_err(|e| warn!("Failed to create optional mDNS discovery socket: {e:?}"))
        .ok();

    let direct_client_listener = alvr_sockets::get_client_listener(DIRECT_ACCEPT_POLL_TIMEOUT)
        .inspect_err(|e| {
            error!(
                "Failed to bind direct client listener on TCP port {}: {e}",
                alvr_sockets::SERVER_PORT
            );
        })
        .ok();

    if welcome_socket.is_none() && direct_client_listener.is_none() {
        error!("Neither direct IP+PIN listener nor mDNS discovery socket could be created");
        return;
    }

    let mut wired_connection = None;
    let mut last_outbound_attempt = Instant::now() - RETRY_CONNECT_MIN_INTERVAL;
    let pin_rate_limiter = Arc::new(Mutex::new(PinRateLimiter::default()));
    let direct_worker_pool = DirectConnectWorkerPool::new(MAX_DIRECT_CONNECT_WORKERS, {
        let ctx = Arc::clone(&ctx);
        let lifecycle_state = Arc::clone(&lifecycle_state);
        let pin_rate_limiter = Arc::clone(&pin_rate_limiter);
        move |(handshake_connection, client_ip)| {
            handle_direct_client_connection(
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&pin_rate_limiter),
                handshake_connection,
                client_ip,
            );
        }
    });

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if let Some(listener) = &direct_client_listener
            && let Ok((handshake_connection, client_ip)) = HandshakeConnection::connect_to(
                HANDSHAKE_ACTION_TIMEOUT,
                alvr_sockets::PeerType::DirectClient(listener),
            )
            && direct_worker_pool
                .try_dispatch((handshake_connection, client_ip))
                .is_err()
        {
            warn!(
                "Dropping direct client connection from {client_ip}: all {MAX_DIRECT_CONNECT_WORKERS} handshake worker slots are busy"
            );
        }

        if last_outbound_attempt.elapsed() < RETRY_CONNECT_MIN_INTERVAL {
            if direct_client_listener.is_none() {
                thread::sleep(DIRECT_ACCEPT_POLL_TIMEOUT);
            }
            continue;
        }
        last_outbound_attempt = Instant::now();

        dbg_connection!("discovery_loop: Try connect to wired device");

        let mut wired_client_ips = HashMap::new();
        if SESSION_MANAGER
            .read()
            .client_list()
            .iter()
            .any(|(hostname, info)| {
                info.connection_state == ConnectionState::Disconnected
                    && hostname.as_str() == WIRED_CLIENT_HOSTNAME
            })
        {
            // Make sure the wired connection is created once and kept alive
            let wired_connection = if let Some(connection) = &wired_connection {
                connection
            } else {
                let connection = match WiredConnection::new(
                    FILESYSTEM_LAYOUT.get().unwrap(),
                    |downloaded, maybe_total| {
                        if let Some(total) = maybe_total {
                            alvr_events::send_event(EventType::Adb(AdbEvent {
                                download_progress: downloaded as f32 / total as f32,
                            }));
                        };
                    },
                ) {
                    Ok(connection) => connection,
                    Err(e) => {
                        error!("{e:?}");
                        thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                        continue;
                    }
                };

                wired_connection = Some(connection);

                wired_connection.as_ref().unwrap()
            };

            let client_type;
            let client_autolaunch;
            {
                let session_manager_lock = SESSION_MANAGER.read();
                let connection = &session_manager_lock.settings().connection;
                client_type = connection.wired_client_type.clone();
                client_autolaunch = connection.wired_client_autolaunch.as_option().cloned();
            }

            let status = match wired_connection.setup(CLIENT_PORT, &client_type, client_autolaunch)
            {
                Ok(status) => status,
                Err(e) => {
                    error!("{e:?}");
                    thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                    continue;
                }
            };

            #[cfg_attr(not(debug_assertions), expect(unused_variables))]
            if let WiredConnectionStatus::NotReady(s) = status {
                dbg_connection!("discovery_loop: Wired connection not ready: {s}");
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }

            let client_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
            wired_client_ips.insert(client_ip, WIRED_CLIENT_HOSTNAME.to_owned());
        }

        if !wired_client_ips.is_empty()
            && try_connect(
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                wired_client_ips,
            )
            .is_ok()
        {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
            continue;
        }

        dbg_connection!("discovery_loop: Try connect to manual IPs");

        let available_manual_client_ips = {
            let mut manual_client_ips = HashMap::new();
            for (hostname, connection_info) in
                SESSION_MANAGER
                    .read()
                    .client_list()
                    .iter()
                    .filter(|(hostname, info)| {
                        info.connection_state == ConnectionState::Disconnected
                            && hostname.as_str() != WIRED_CLIENT_HOSTNAME
                    })
            {
                for ip in &connection_info.manual_ips {
                    manual_client_ips.insert(*ip, hostname.clone());
                }
            }
            manual_client_ips
        };

        if !available_manual_client_ips.is_empty()
            && try_connect(
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                available_manual_client_ips,
            )
            .is_ok()
        {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
            continue;
        }

        let discovery_config = SESSION_MANAGER
            .read()
            .settings()
            .connection
            .client_discovery
            .clone();
        if let Switch::Enabled(config) = discovery_config
            && let Some(welcome_socket) = &welcome_socket
        {
            dbg_connection!("discovery_loop: Discovering clients");

            let clients = match welcome_socket.recv_all() {
                Ok(clients) => clients,
                Err(e) => {
                    warn!("mDNS listening error: {e:?}");
                    continue;
                }
            };

            if clients.is_empty() {
                continue;
            }

            for (client_hostname, client_ip) in clients {
                let trusted = {
                    let mut session_manager = SESSION_MANAGER.write();

                    session_manager.update_client_connections(
                        client_hostname.clone(),
                        ClientConnectionsAction::AddIfMissing {
                            trusted: false,
                            manual_ips: vec![],
                        },
                    );

                    if config.auto_trust_clients {
                        session_manager.update_client_connections(
                            client_hostname.clone(),
                            ClientConnectionsAction::Trust,
                        );
                    }

                    session_manager
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.trusted)
                };

                // do not attempt connection if the client is already connected
                if trusted
                    && SESSION_MANAGER
                        .read()
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.connection_state == ConnectionState::Disconnected)
                    && let Err(e) = try_connect(
                        Arc::clone(&ctx),
                        Arc::clone(&lifecycle_state),
                        [(client_ip, client_hostname.clone())].into_iter().collect(),
                    )
                {
                    error!("Could not initiate connection for {client_hostname}: {e}");
                }
            }
        } else if direct_client_listener.is_none() {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
        }
    }

    direct_worker_pool.shutdown();

    alvr_common::dbg_connection!("discovery_loop: Joining connection threads");

    // At this point, LIFECYCLE_STATE == ShuttingDown, so all threads are already terminating
    for thread in ctx.connection_threads.lock().drain(..) {
        thread.join().ok();
    }

    alvr_common::dbg_connection!("discovery_loop: End");
}

#[derive(Clone, Copy, Debug)]
struct PinRateLimiterConfig {
    attempt_window: Duration,
    max_failures_per_ip: u32,
    ip_cooldown: Duration,
    max_global_failures: u32,
    global_cooldown: Duration,
    max_tracked_ips: usize,
}

impl Default for PinRateLimiterConfig {
    fn default() -> Self {
        Self {
            attempt_window: PIN_ATTEMPT_WINDOW,
            max_failures_per_ip: PIN_MAX_FAILURES_PER_IP,
            ip_cooldown: PIN_IP_COOLDOWN,
            max_global_failures: PIN_MAX_GLOBAL_FAILURES,
            global_cooldown: PIN_GLOBAL_COOLDOWN,
            max_tracked_ips: PIN_MAX_TRACKED_IPS,
        }
    }
}

struct IpPinAttemptState {
    failed_attempts: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
    last_seen: Instant,
}

struct GlobalPinAttemptState {
    failed_attempts: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

struct PinRateLimiter {
    config: PinRateLimiterConfig,
    per_ip: HashMap<IpAddr, IpPinAttemptState>,
    global: GlobalPinAttemptState,
}

impl Default for PinRateLimiter {
    fn default() -> Self {
        Self::new(PinRateLimiterConfig::default(), Instant::now())
    }
}

impl PinRateLimiter {
    fn new(config: PinRateLimiterConfig, now: Instant) -> Self {
        Self {
            config,
            per_ip: HashMap::new(),
            global: GlobalPinAttemptState {
                failed_attempts: 0,
                window_start: now,
                locked_until: None,
            },
        }
    }

    fn prune(&mut self, now: Instant) {
        self.per_ip.retain(|_, entry| {
            if let Some(until) = entry.locked_until {
                now < until
            } else {
                now.saturating_duration_since(entry.window_start) < self.config.attempt_window
            }
        });

        if let Some(until) = self.global.locked_until {
            if now >= until {
                self.global.locked_until = None;
                self.global.failed_attempts = 0;
                self.global.window_start = now;
            }
        } else if now.saturating_duration_since(self.global.window_start)
            >= self.config.attempt_window
        {
            self.global.failed_attempts = 0;
            self.global.window_start = now;
        }
    }

    fn check_allowed(&mut self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        self.prune(now);

        let global_remaining = self
            .global
            .locked_until
            .filter(|until| now < *until)
            .map(|until| until.saturating_duration_since(now));

        let ip_remaining = self
            .per_ip
            .get(&ip)
            .and_then(|entry| entry.locked_until)
            .filter(|until| now < *until)
            .map(|until| until.saturating_duration_since(now));

        match (global_remaining, ip_remaining) {
            (Some(g), Some(i)) => Err(g.max(i)),
            (Some(g), None) => Err(g),
            (None, Some(i)) => Err(i),
            (None, None) => Ok(()),
        }
    }

    fn record_failure(&mut self, ip: IpAddr, now: Instant) {
        self.prune(now);

        if now.saturating_duration_since(self.global.window_start) >= self.config.attempt_window {
            self.global.failed_attempts = 0;
            self.global.window_start = now;
        }
        self.global.failed_attempts = self.global.failed_attempts.saturating_add(1);
        if self.global.failed_attempts >= self.config.max_global_failures {
            self.global.locked_until = Some(now + self.config.global_cooldown);
        }

        if self.config.max_tracked_ips == 0 {
            return;
        }

        if !self.per_ip.contains_key(&ip) && self.per_ip.len() >= self.config.max_tracked_ips {
            // Prefer evicting the oldest non-locked IP first so an IP-rotation flood cannot
            // displace active lockouts; otherwise evict the oldest tracked IP overall.
            let victim = self
                .per_ip
                .iter()
                .filter(|(_, entry)| entry.locked_until.is_none())
                .min_by_key(|(_, entry)| entry.last_seen)
                .or_else(|| self.per_ip.iter().min_by_key(|(_, entry)| entry.last_seen))
                .map(|(k, _)| *k);
            if let Some(victim_ip) = victim {
                self.per_ip.remove(&victim_ip);
            }
        }

        let entry = self.per_ip.entry(ip).or_insert_with(|| IpPinAttemptState {
            failed_attempts: 0,
            window_start: now,
            locked_until: None,
            last_seen: now,
        });

        if now.saturating_duration_since(entry.window_start) >= self.config.attempt_window {
            entry.failed_attempts = 0;
            entry.window_start = now;
        }
        entry.failed_attempts = entry.failed_attempts.saturating_add(1);
        entry.last_seen = now;
        if entry.failed_attempts >= self.config.max_failures_per_ip {
            entry.locked_until = Some(now + self.config.ip_cooldown);
        }
    }

    fn record_success(&mut self, ip: IpAddr) {
        self.per_ip.remove(&ip);
    }
}

struct DirectConnectPoolState<T> {
    pending: VecDeque<T>,
    active_workers: usize,
    shutting_down: bool,
}

struct DirectConnectWorkerPool<T: Send + 'static> {
    max_workers: usize,
    shared: Arc<(Mutex<DirectConnectPoolState<T>>, Condvar)>,
}

impl<T: Send + 'static> DirectConnectWorkerPool<T> {
    fn new<F>(max_workers: usize, handler: F) -> Self
    where
        F: Fn(T) + Send + Sync + 'static,
    {
        let shared = Arc::new((
            Mutex::new(DirectConnectPoolState {
                pending: VecDeque::with_capacity(max_workers),
                active_workers: 0,
                shutting_down: false,
            }),
            Condvar::new(),
        ));
        let handler = Arc::new(handler);

        for worker_idx in 0..max_workers {
            let shared = Arc::clone(&shared);
            let handler = Arc::clone(&handler);
            let _ = thread::Builder::new()
                .name(format!("alvr-direct-handshake-{worker_idx}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let (lock, cvar) = &*shared;
                            let mut state = lock.lock();
                            while state.pending.is_empty() && !state.shutting_down {
                                cvar.wait(&mut state);
                            }
                            if state.shutting_down {
                                break;
                            }
                            let job = state.pending.pop_front().unwrap();
                            state.active_workers += 1;
                            job
                        };

                        handler(job);

                        let (lock, _) = &*shared;
                        let mut state = lock.lock();
                        state.active_workers -= 1;
                    }
                });
        }

        Self {
            max_workers,
            shared,
        }
    }

    fn try_dispatch(&self, job: T) -> Result<(), T> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock();
        if state.shutting_down || state.active_workers + state.pending.len() >= self.max_workers {
            return Err(job);
        }
        state.pending.push_back(job);
        cvar.notify_one();
        Ok(())
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock();
        state.shutting_down = true;
        state.pending.clear();
        cvar.notify_all();
    }
}

impl<T: Send + 'static> Drop for DirectConnectWorkerPool<T> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DirectConnectAction {
    ReplyOnly(DirectConnectResponse),
    StartStream { hostname: String },
}

fn validate_direct_hostname(raw_hostname: &str) -> Result<&str, DirectConnectResponse> {
    let client_hostname = raw_hostname.trim();
    if client_hostname.is_empty() {
        return Err(DirectConnectResponse::InvalidRequest(
            "Empty client hostname".to_owned(),
        ));
    }
    if client_hostname.len() > MAX_DIRECT_HOSTNAME_LEN {
        return Err(DirectConnectResponse::InvalidRequest(format!(
            "Client hostname exceeds maximum length of {MAX_DIRECT_HOSTNAME_LEN} bytes"
        )));
    }
    Ok(client_hostname)
}

#[cfg(test)]
fn process_direct_connect_request(
    session_manager: &mut alvr_server_io::ServerSessionManager,
    request: &DirectConnectRequest,
    client_ip: IpAddr,
) -> DirectConnectAction {
    process_direct_connect_request_with_limiter(
        session_manager,
        request,
        client_ip,
        None,
        Instant::now(),
    )
}

fn process_direct_connect_request_with_limiter(
    session_manager: &mut alvr_server_io::ServerSessionManager,
    request: &DirectConnectRequest,
    client_ip: IpAddr,
    mut pin_rate_limiter: Option<&mut PinRateLimiter>,
    now: Instant,
) -> DirectConnectAction {
    match request {
        DirectConnectRequest::CheckStatus { hostname } => {
            let client_hostname = match validate_direct_hostname(hostname) {
                Ok(hostname) => hostname,
                Err(resp) => return DirectConnectAction::ReplyOnly(resp),
            };

            let Some(entry) = session_manager.client_list().get(client_hostname) else {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::PinRequired);
            };

            if entry.trusted {
                DirectConnectAction::ReplyOnly(DirectConnectResponse::Accepted)
            } else {
                session_manager.update_client_connections(
                    client_hostname.to_owned(),
                    ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
                );
                DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
            }
        }
        DirectConnectRequest::Pair {
            hostname,
            display_name,
            pin,
        } => {
            let client_hostname = match validate_direct_hostname(hostname) {
                Ok(hostname) => hostname,
                Err(resp) => return DirectConnectAction::ReplyOnly(resp),
            };

            let display_name = display_name.trim();
            if display_name.len() > MAX_DIRECT_DISPLAY_NAME_LEN {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(
                    format!(
                        "Display name exceeds maximum length of {MAX_DIRECT_DISPLAY_NAME_LEN} bytes"
                    ),
                ));
            }
            if pin.trim().len() > MAX_DIRECT_PIN_LEN {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(
                    format!("PIN exceeds maximum length of {MAX_DIRECT_PIN_LEN} bytes"),
                ));
            }

            // Already-trusted devices never need a PIN again.
            if session_manager
                .client_list()
                .get(client_hostname)
                .is_some_and(|c| c.trusted)
            {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::Accepted);
            }

            if let Some(limiter) = pin_rate_limiter.as_deref_mut()
                && let Err(retry_after) = limiter.check_allowed(client_ip, now)
            {
                let retry_secs = retry_after.as_millis().div_ceil(1000).max(1);
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(
                    format!("Too many failed PIN attempts. Retry in {retry_secs}s"),
                ));
            }

            let expected_pin = session_manager.session().pairing_pin.clone();
            if !alvr_session::verify_pairing_pin(&expected_pin, pin) {
                if let Some(limiter) = pin_rate_limiter.as_deref_mut() {
                    limiter.record_failure(client_ip, now);
                }
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidPin);
            }

            if let Some(limiter) = pin_rate_limiter {
                limiter.record_success(client_ip);
            }

            let client_hostname = client_hostname.to_owned();
            let effective_name = if display_name.is_empty() {
                "VR Client".to_owned()
            } else {
                display_name.to_owned()
            };

            // Add as untrusted so PC Dashboard prompts the user to click "Trust".
            session_manager.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::AddIfMissing {
                    trusted: false,
                    manual_ips: vec![],
                },
            );
            session_manager.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::SetDisplayName(effective_name),
            );
            session_manager.update_client_connections(
                client_hostname,
                ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
            );

            DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
        }
        DirectConnectRequest::Connect { hostname } => {
            let client_hostname = match validate_direct_hostname(hostname) {
                Ok(hostname) => hostname,
                Err(resp) => return DirectConnectAction::ReplyOnly(resp),
            };

            let Some(entry) = session_manager.client_list().get(client_hostname).cloned() else {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::PinRequired);
            };

            if !entry.trusted {
                session_manager.update_client_connections(
                    client_hostname.to_owned(),
                    ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
                );
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust);
            }

            if entry.connection_state != ConnectionState::Disconnected {
                return DirectConnectAction::ReplyOnly(DirectConnectResponse::AlreadyConnected);
            }

            let client_hostname = client_hostname.to_owned();
            session_manager.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
            );
            session_manager.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::SetConnectionState(ConnectionState::Connecting),
            );

            DirectConnectAction::StartStream {
                hostname: client_hostname,
            }
        }
    }
}

fn handle_direct_client_connection(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    pin_rate_limiter: Arc<Mutex<PinRateLimiter>>,
    mut handshake_connection: HandshakeConnection,
    client_ip: IpAddr,
) {
    let request = match handshake_connection
        .recv_with_limit::<DirectConnectRequest, DIRECT_CONNECT_MAX_FRAME_SIZE>(
            HANDSHAKE_ACTION_TIMEOUT,
        ) {
        Ok(req) => req,
        Err(e) => {
            debug!("Direct client handshake from {client_ip} failed reading request: {e}");
            return;
        }
    };

    if *lifecycle_state.read() == LifecycleState::ShuttingDown {
        return;
    }

    let action = {
        let mut session_manager = SESSION_MANAGER.write();
        let mut limiter = pin_rate_limiter.lock();
        process_direct_connect_request_with_limiter(
            &mut session_manager,
            &request,
            client_ip,
            Some(&mut limiter),
            Instant::now(),
        )
    };

    let client_hostname = match action {
        DirectConnectAction::StartStream { hostname } => hostname,
        DirectConnectAction::ReplyOnly(response) => {
            match &response {
                DirectConnectResponse::InvalidPin => {
                    warn!("Rejected pairing attempt from {client_ip}: invalid PIN");
                }
                DirectConnectResponse::PendingTrust => {
                    info!("Client from {client_ip} verified PIN and is waiting for PC trust");
                }
                DirectConnectResponse::PinRequired => {
                    debug!("Unpaired client from {client_ip} requires PIN pairing");
                }
                DirectConnectResponse::AlreadyConnected => {
                    info!("Direct client from {client_ip} is already active");
                }
                DirectConnectResponse::InvalidRequest(reason) => {
                    warn!("Rejected direct request from {client_ip}: {reason}");
                }
                DirectConnectResponse::Accepted => {
                    debug!("Direct client from {client_ip} confirmed already trusted");
                }
            }
            if let Err(e) = handshake_connection.send(&response) {
                debug!("Failed sending direct-connect response to {client_ip}: {e}");
            }
            return;
        }
    };

    if let Err(e) = handshake_connection.send(&DirectConnectResponse::Accepted) {
        debug!("Failed sending direct-connect acceptance to {client_hostname}: {e}");
        SESSION_MANAGER.write().update_client_connections(
            client_hostname,
            ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected),
        );
        return;
    }

    info!("Accepted trusted direct connection from {client_hostname} ({client_ip})");

    let connection_result =
        match handshake_connection.recv::<ClientConnectionResult>(HANDSHAKE_ACTION_TIMEOUT) {
            Ok(res) => res,
            Err(e) => {
                error!("Direct client handshake error for {client_hostname}: {e}");
                SESSION_MANAGER.write().update_client_connections(
                    client_hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected),
                );
                return;
            }
        };

    if *lifecycle_state.read() == LifecycleState::ShuttingDown {
        SESSION_MANAGER.write().update_client_connections(
            client_hostname,
            ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected),
        );
        return;
    }

    spawn_client_connection_thread(
        ctx,
        lifecycle_state,
        handshake_connection,
        connection_result,
        client_hostname,
        client_ip,
    );
}

fn try_connect(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    mut client_ips: HashMap<IpAddr, String>,
) -> ConResult {
    dbg_connection!("try_connect: Finding client and creating handshake connection");

    let (handshake_connection, client_ip, connection_result) = alvr_sockets::connect_to_client(
        client_ips.keys().cloned().collect(),
        Duration::from_secs(1),
    )?;

    let Some(client_hostname) = client_ips.remove(&client_ip) else {
        con_bail!("unreachable");
    };

    spawn_client_connection_thread(
        ctx,
        lifecycle_state,
        handshake_connection,
        connection_result,
        client_hostname,
        client_ip,
    );

    Ok(())
}

fn spawn_client_connection_thread(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    handshake_connection: HandshakeConnection,
    connection_result: ClientConnectionResult,
    client_hostname: String,
    client_ip: IpAddr,
) {
    dbg_connection!("spawn_client_connection_thread: Pushing new client connection thread");

    ctx.connection_threads.lock().push(thread::spawn({
        let ctx = Arc::clone(&ctx);
        move || {
            if let Err(e) = connection_pipeline(
                Arc::clone(&ctx),
                lifecycle_state,
                handshake_connection,
                connection_result,
                client_hostname.clone(),
                client_ip,
            ) {
                error!("Handshake error for {client_hostname}: {e}");
            }

            let mut clients_to_be_removed = ctx.clients_to_be_removed.lock();

            let action = if clients_to_be_removed.contains(&client_hostname) {
                clients_to_be_removed.remove(&client_hostname);

                ClientConnectionsAction::RemoveEntry
            } else {
                ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected)
            };
            SESSION_MANAGER
                .write()
                .update_client_connections(client_hostname, action);
        }
    }));
}

fn connection_pipeline(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    handshake_connection: HandshakeConnection,
    connection_result: ClientConnectionResult,
    client_hostname: String,
    client_ip: IpAddr,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    // This session lock will make sure settings and client list cannot be changed while connecting
    // to thos client, no other client can connect until handshake is finished. It will then be
    // temporarily relocked while shutting down the threads.
    let mut session_manager_lock = SESSION_MANAGER.write();

    dbg_connection!("connection_pipeline: Setting client state in session");
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Connecting),
    );
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
    );

    let maybe_streaming_caps =
        if let ClientConnectionResult::ConnectionAccepted(info) = connection_result {
            session_manager_lock.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::SetDisplayName(info.platform_string),
            );

            if info.client_protocol_id != alvr_common::protocol_id_u64() {
                warn!(
                    "Trusted client is incompatible! Expected protocol ID: {}, found: {}",
                    alvr_common::protocol_id_u64(),
                    info.client_protocol_id,
                );

                return Ok(());
            }

            info.streaming_capabilities
        } else {
            debug!("Found client in standby. Retrying");
            return Ok(());
        };

    let Some(streaming_caps) = maybe_streaming_caps else {
        con_bail!("Only streaming clients are supported for now");
    };

    let initial_settings = session_manager_lock.settings().clone();

    fn get_view_res(config: FrameSize, default_res: UVec2) -> UVec2 {
        let res = match config {
            FrameSize::Scale(scale) => default_res.as_vec2() * scale,
            FrameSize::Absolute { width, height } => {
                let width = width as f32;
                Vec2::new(
                    width,
                    height.map_or_else(
                        || {
                            let default_res = default_res.as_vec2();
                            width * default_res.y / default_res.x
                        },
                        |h| h as f32,
                    ),
                )
            }
        };

        UVec2::new(align32(res.x), align32(res.y))
    }

    let mut transcoding_view_resolution = get_view_res(
        initial_settings.video.transcoding_view_resolution.clone(),
        streaming_caps.default_view_resolution,
    );
    if transcoding_view_resolution.x > streaming_caps.max_view_resolution.x
        || transcoding_view_resolution.y > streaming_caps.max_view_resolution.y
    {
        warn!(
            "Chosen resolution {}x{} exceeds client maximum supported resolution of {}x{}. \
            Using maximum supported resolution at same aspect ratio.",
            transcoding_view_resolution.x,
            transcoding_view_resolution.y,
            streaming_caps.max_view_resolution.x,
            streaming_caps.max_view_resolution.y,
        );

        let transcoding_ratio =
            transcoding_view_resolution.x as f32 / transcoding_view_resolution.y as f32;

        if transcoding_ratio
            > streaming_caps.max_view_resolution.x as f32
                / streaming_caps.max_view_resolution.y as f32
        {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.x as f32),
                align32(streaming_caps.max_view_resolution.x as f32 / transcoding_ratio),
            );
        } else {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.y as f32 * transcoding_ratio),
                align32(streaming_caps.max_view_resolution.y as f32),
            );
        }
    }

    let emulated_headset_view_resolution = get_view_res(
        initial_settings
            .video
            .emulated_headset_view_resolution
            .clone(),
        streaming_caps.default_view_resolution,
    );

    let fps = {
        let mut best_match = 0_f32;
        let mut min_diff = f32::MAX;
        for rate in &streaming_caps.refresh_rates {
            let diff = (*rate - initial_settings.video.preferred_fps).abs();
            if diff < min_diff {
                best_match = *rate;
                min_diff = diff;
            }
        }
        best_match
    };

    if !streaming_caps
        .refresh_rates
        .contains(&initial_settings.video.preferred_fps)
    {
        warn!("Chosen refresh rate not supported. Using {fps}Hz");
    }

    let foveated_encoding = if let Switch::Enabled(config) =
        &initial_settings.video.foveated_encoding
    {
        if streaming_caps.foveated_encoding || config.force_enable {
            let mut params = AlvrFoveatedEncodingParams {
                edge_ratio: config.edge_ratio,
                ..Default::default()
            };

            for (axis, resolution) in transcoding_view_resolution
                .to_array()
                .into_iter()
                .enumerate()
            {
                let resolution = resolution as f32;
                // # Safety: `axis` comes from a two-element resolution array, and each
                // configuration array also contains exactly two axes.
                let (center_size, center_shift, edge_ratio) = (
                    config.center_size[axis],
                    config.center_shift[axis],
                    config.edge_ratio[axis],
                );
                let edge_size = resolution - center_size * resolution;

                // Preserve the existing C++ encoder's operation order and double intermediates.
                let center_size = (1.0
                    - (edge_size as f64 / (edge_ratio as f64 * 2.0)).ceil()
                        * (edge_ratio as f64 * 2.0)
                        / resolution as f64) as f32;
                let edge_size = resolution - center_size * resolution;
                let center_shift =
                    align_foveation_center_shift(center_shift, edge_size, edge_ratio);

                let scale =
                    (center_size as f64 + (1.0 - center_size as f64) / edge_ratio as f64) as f32;
                let optimized_resolution = scale * resolution;
                let encoded_resolution = (optimized_resolution / 32.0).ceil() as u32 * 32;

                // # Safety: `axis` is 0 or 1; all output axis arrays and the eye array have length 2.
                (
                    params.encoded_view_resolution[axis],
                    params.view_ratio[axis],
                    params.center_size[axis],
                    params.center_shifts[0][axis],
                    params.center_shifts[1][axis],
                ) = (
                    encoded_resolution,
                    optimized_resolution / encoded_resolution as f32,
                    center_size,
                    center_shift,
                    center_shift,
                );
            }

            Some(params)
        } else {
            warn!("Foveated encoding is not supported by the client.");

            None
        }
    } else {
        None
    };

    let encoder_profile = if initial_settings.video.encoder_config.h264_profile == H264Profile::High
    {
        let profile = if streaming_caps.encoder_high_profile {
            H264Profile::High
        } else {
            H264Profile::Main
        };

        if profile != H264Profile::High {
            warn!("High profile encoding is not supported by the client.");
        }

        profile
    } else {
        initial_settings.video.encoder_config.h264_profile
    };

    let mut enable_10_bits_encoding = initial_settings
        .video
        .encoder_config
        .use_10bit
        .unwrap_or(streaming_caps.prefer_10bit);

    if enable_10_bits_encoding && !streaming_caps.encoder_10_bits {
        warn!("10 bits encoding is not supported by the client.");
        enable_10_bits_encoding = false
    }

    let enable_hdr = initial_settings
        .video
        .encoder_config
        .hdr
        .enable
        .unwrap_or(streaming_caps.prefer_hdr);

    let encoding_gamma = initial_settings
        .video
        .encoder_config
        .encoding_gamma
        .unwrap_or(streaming_caps.preferred_encoding_gamma);

    let codec = if initial_settings.video.preferred_codec == CodecType::AV1 {
        let codec = if streaming_caps.encoder_av1 {
            CodecType::AV1
        } else {
            CodecType::Hevc
        };

        if codec != CodecType::AV1 {
            warn!("AV1 encoding is not supported by the client.");
        }

        codec
    } else {
        initial_settings.video.preferred_codec
    };

    #[cfg(not(target_os = "windows"))]
    let game_audio_sample_rate = 44100;

    #[cfg(target_os = "windows")]
    let game_audio_sample_rate =
        if let Switch::Enabled(game_audio_config) = &initial_settings.audio.game_audio {
            let game_audio_device =
                alvr_audio::new_output(game_audio_config.device.as_ref()).to_con()?;

            if let Switch::Enabled(microphone_config) = &initial_settings.audio.microphone
                && matches!(
                    microphone_config.devices,
                    alvr_session::MicrophoneDevicesConfig::VAC
                        | alvr_session::MicrophoneDevicesConfig::VBCable
                )
            {
                let (sink, _) =
                    alvr_audio::new_virtual_microphone_pair(microphone_config.devices.clone())
                        .to_con()?;

                // VoiceMeeter and Custom devices may have arbitrary internal routing.
                // Therefore, we cannot detect the loopback issue without knowing the routing.
                if alvr_audio::is_same_device(&game_audio_device, &sink) {
                    con_bail!("Game audio and microphone cannot point to the same device!");
                }
            }

            alvr_audio::input_sample_rate(&game_audio_device).to_con()?
        } else {
            0
        };

    dbg_connection!("connection_pipeline: send streaming config");
    let stream_config_packet = StreamConfigPacket::new(
        session_manager_lock.session(),
        ClientNegotiatedStreamingConfig {
            view_resolution: transcoding_view_resolution,
            refresh_rate_hint: fps,
            game_audio_sample_rate,
            foveated_encoding,
            encoding_gamma,
            enable_hdr,
            ext_str: String::new(),
        }
        .with_ext(NegotiatedStreamingConfigExt {}),
    )
    .to_con()?;

    let new_steamvr_hmd_init_config = SteamvrHmdInitConfig {
        eye_resolution_width: transcoding_view_resolution.x,
        eye_resolution_height: transcoding_view_resolution.y,
        target_eye_resolution_width: emulated_headset_view_resolution.x,
        target_eye_resolution_height: emulated_headset_view_resolution.y,
        refresh_rate: fps as _,
    };
    let new_hash = compute_restart_settings_hash(&new_steamvr_hmd_init_config, &initial_settings);
    if session_manager_lock.session().restart_settings_hash != new_hash {
        let mut session = session_manager_lock.session_mut();
        session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
        session.restart_settings_hash = new_hash;

        alvr_sockets::send_restart_signal(handshake_connection, stream_config_packet)?;

        crate::notify_restart_driver();

        *lifecycle_state.write() = LifecycleState::ShuttingDown;

        return Ok(());
    }

    dbg_connection!("connection_pipeline: Finishing handshake");
    let mut socket = SocketConnection::from_client_connection(
        handshake_connection,
        stream_config_packet,
        SocketConnectionConfig {
            timeout: HANDSHAKE_ACTION_TIMEOUT,
            buffer_config: initial_settings.connection.server_buffer_config,
            max_packet_size: initial_settings.connection.packet_size as _,
            dscp: initial_settings.connection.dscp,
            enable_udp: initial_settings
                .connection
                .preferred_stream_transports
                .any_udp(),
        },
    )?;

    dbg_connection!("connection_pipeline: Handshake successful, spawning threads");

    let disconnect_notif = Arc::new(Condvar::new());

    *ctx.statistics_manager.write() = Some(StatisticsManager::new(
        initial_settings.connection.statistics_history_size,
        Duration::from_secs_f32(1.0 / fps),
        if let Switch::Enabled(config) = &initial_settings.headset.controllers {
            config.steamvr_pipeline_frames
        } else {
            0.0
        },
    ));
    *ctx.bitrate_manager.lock() =
        BitrateManager::new(initial_settings.video.bitrate.history_size, fps);
    *ctx.tracking_manager.write() =
        TrackingManager::new(initial_settings.connection.statistics_history_size);

    let preferred_transports = initial_settings.connection.preferred_stream_transports;

    // ---------- VIDEO STREAM ----------

    let (video_channel_sender, video_channel_receiver) =
        std::sync::mpsc::sync_channel(initial_settings.connection.max_queued_server_video_frames);
    *ctx.video_channel_sender.lock() = Some(video_channel_sender);
    let video_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let client_hostname = client_hostname.clone();

        let mut video_sender = socket.request_stream(VIDEO, preferred_transports.video);
        move || {
            while is_streaming(&client_hostname) {
                let VideoPacket {
                    mut header,
                    payload,
                } = match video_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };

                ctx.tracking_manager
                    .read()
                    .unrecenter_view_params(&mut header.global_view_params);

                // todo: use get_buffer and make encoder write to socket buffers directly to avoid copy
                video_sender
                    .send_header_with_payload(&header, &payload)
                    .ok();
            }
        }
    });

    // Audio streams (common for all platforms)
    let mut microphone_receiver =
        socket.subscribe_to_stream(AUDIO, preferred_transports.microphone, MAX_UNREAD_PACKETS);
    let game_audio_sender = socket.request_stream(AUDIO, preferred_transports.game_audio);

    // ---------- GAME AUDIO THREAD (NON-LINUX) ----------

    #[cfg(not(target_os = "linux"))]
    let game_audio_thread = if let Switch::Enabled(config) =
        initial_settings.audio.game_audio.clone()
    {
        #[cfg(windows)]
        let ctx = Arc::clone(&ctx);

        let client_hostname = client_hostname.clone();
        thread::spawn(move || {
            while is_streaming(&client_hostname) {
                {
                    let device = match alvr_audio::new_output(config.device.as_ref()) {
                        Ok(data) => data,
                        Err(e) => {
                            warn!("New audio device failed: {e:?}");
                            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                            continue;
                        }
                    };

                    #[cfg(windows)]
                    if let Ok(id) = alvr_audio::get_windows_device_id(&device) {
                        let prop = alvr_session::OpenvrProperty {
                            key: alvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id,
                        };
                        ctx.events_sender
                            .send(ServerCoreEvent::SetOpenvrProperty {
                                device_id: *alvr_common::HEAD_ID,
                                prop,
                            })
                            .ok();
                    } else {
                        continue;
                    };

                    if let Err(e) = alvr_audio::record_audio_blocking(
                        Arc::new({
                            let client_hostname = client_hostname.clone();
                            move || is_streaming(&client_hostname)
                        }),
                        game_audio_sender.clone(),
                        &device,
                        2,
                        config.mute_when_streaming,
                    ) {
                        error!("Audio record error: {e:?}");
                    }

                    #[cfg(windows)]
                    if let Ok(id) = alvr_audio::new_output(None)
                        .and_then(|d| alvr_audio::get_windows_device_id(&d))
                    {
                        let prop = alvr_session::OpenvrProperty {
                            key: alvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id,
                        };
                        ctx.events_sender
                            .send(ServerCoreEvent::SetOpenvrProperty {
                                device_id: *alvr_common::HEAD_ID,
                                prop,
                            })
                            .ok();
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- MICROPHONE THREAD (NON-LINUX) ----------

    #[cfg(not(target_os = "linux"))]
    let microphone_thread = if let Switch::Enabled(config) =
        initial_settings.audio.microphone.clone()
    {
        #[allow(unused_variables)]
        let (sink, source) = alvr_audio::new_virtual_microphone_pair(config.devices).to_con()?;

        #[cfg(windows)]
        if let Ok(id) = alvr_audio::get_windows_device_id(&source) {
            ctx.events_sender
                .send(ServerCoreEvent::SetOpenvrProperty {
                    device_id: *alvr_common::HEAD_ID,
                    prop: alvr_session::OpenvrProperty {
                        key: alvr_session::OpenvrPropKey::AudioDefaultRecordingDeviceIdString,
                        value: id,
                    },
                })
                .ok();
        }

        let client_hostname = client_hostname.clone();

        thread::spawn(move || {
            alvr_common::show_err(alvr_audio::play_audio_loop(
                {
                    let client_hostname = client_hostname.clone();
                    move || is_streaming(&client_hostname)
                },
                &sink,
                1,
                streaming_caps.microphone_sample_rate,
                config.buffering,
                &mut microphone_receiver,
            ));
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- LINUX AUDIO THREAD (GAME AUDIO AND MICROPHONE) ----------

    #[cfg(target_os = "linux")]
    let audio_thread = {
        use alvr_audio::linux::{self, AudioInfo};
        let mic = if let Switch::Enabled(config) = initial_settings.audio.microphone.clone() {
            Some((
                AudioInfo {
                    sample_rate: streaming_caps.microphone_sample_rate,
                    channel_count: 1,
                },
                config.buffering,
            ))
        } else {
            None
        };

        let audio_info = initial_settings
            .audio
            .game_audio
            .enabled()
            .then_some(AudioInfo {
                sample_rate: game_audio_sample_rate,
                channel_count: 2,
            });

        if mic.is_some() || audio_info.is_some() {
            let client_hostname = client_hostname.clone();
            thread::spawn(move || {
                linux::audio_loop(
                    {
                        let client_hostname = client_hostname.clone();
                        move || is_streaming(&client_hostname)
                    },
                    game_audio_sender,
                    audio_info,
                    &mut microphone_receiver,
                    mic,
                );
            })
        } else {
            thread::spawn(|| ())
        }
    };

    //---------- TRACKING STREAM ----------

    let tracking_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let initial_settings = initial_settings.clone();
        let client_hostname = client_hostname.clone();

        let tracking_receiver =
            socket.subscribe_to_stream(TRACKING, preferred_transports.tracking, MAX_UNREAD_PACKETS);
        move || {
            tracking::tracking_loop(&ctx, initial_settings, tracking_receiver, || {
                is_streaming(&client_hostname)
            });
        }
    });

    // ---------- HAPTICS STREAM ----------

    let haptics_sender = socket.request_stream(HAPTICS, preferred_transports.haptics);
    *ctx.haptics_sender.lock() = Some(haptics_sender);

    // ---------- STATISTICS STREAM ----------

    let statistics_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let client_hostname = client_hostname.clone();

        let mut statics_receiver = socket.subscribe_to_stream::<ClientStatistics>(
            STATISTICS,
            preferred_transports.statistics,
            MAX_UNREAD_PACKETS,
        );
        move || {
            while is_streaming(&client_hostname) {
                let data = match statics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(stats) => stats,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(client_stats) = data.get_header() else {
                    return;
                };

                if let Some(stats) = &mut *ctx.statistics_manager.write() {
                    let timestamp = client_stats.target_timestamp;
                    let decoder_latency = client_stats.video_decode;
                    let (network_latency, game_latency) = stats.report_statistics(client_stats);

                    ctx.events_sender
                        .send(ServerCoreEvent::GameRenderLatencyFeedback(game_latency))
                        .ok();

                    let session_manager_lock = SESSION_MANAGER.read();
                    ctx.bitrate_manager.lock().report_frame_latencies(
                        &session_manager_lock.settings().video.bitrate.mode,
                        timestamp,
                        network_latency,
                        decoder_latency,
                    );
                }
            }
        }
    });

    // ---------- CONTROL SEND STREAM ----------

    let control_sender = Arc::new(Mutex::new(
        socket.request_stream(CONTROL, SocketTransport::Tcp),
    ));
    *ctx.control_sender.lock() = Some(Arc::clone(&control_sender));

    let real_time_update_thread = thread::spawn({
        let control_sender = Arc::clone(&control_sender);
        let client_hostname = client_hostname.clone();
        move || {
            let mut previous_config = None;
            while is_streaming(&client_hostname) {
                let config = {
                    let session_manager_lock = SESSION_MANAGER.read();
                    let settings = session_manager_lock.settings();

                    RealTimeConfig::from_settings(settings)
                };

                let same_config = previous_config.as_ref().is_some_and(|prev| config == *prev);
                if !same_config {
                    previous_config = Some(config.clone());

                    control_sender
                        .lock()
                        .send_header(&ServerControlPacket::RealTimeConfig(config))
                        .ok();
                }

                thread::sleep(REAL_TIME_UPDATE_INTERVAL);
            }
        }
    });

    let keepalive_thread = thread::spawn({
        let control_sender = Arc::clone(&control_sender);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let client_hostname = client_hostname.clone();
        move || {
            while is_streaming(&client_hostname) {
                if let Err(e) = control_sender
                    .lock()
                    .send_header(&ServerControlPacket::KeepAlive)
                {
                    info!("Client disconnected. Cause: {e:?}");

                    disconnect_notif.notify_one();

                    return;
                }

                thread::sleep(KEEPALIVE_INTERVAL);
            }
        }
    });

    // ---------- CONTROL RECEIVE STREAM ----------

    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);

        let controllers_config = session_manager_lock
            .settings()
            .headset
            .controllers
            .as_option();
        let mut controller_button_mapping_manager = controllers_config.map(|config| {
            if let Some(mappings) = &config.button_mappings {
                ButtonMappingManager::new_manual(mappings)
            } else {
                ButtonMappingManager::new_automatic(
                    &CONTROLLER_PROFILE_INFO
                        .get(&alvr_common::hash_string(QUEST_CONTROLLER_PROFILE_PATH))
                        .unwrap()
                        .button_set,
                    &config.emulation_mode,
                    &config.button_mapping_config,
                )
            }
        });
        let controllers_emulation_mode =
            controllers_config.map(|config| config.emulation_mode.clone());

        let disconnect_notif = Arc::clone(&disconnect_notif);
        let control_sender = Arc::clone(&control_sender);
        let client_hostname = client_hostname.clone();

        let mut control_receiver =
            socket.subscribe_to_stream(CONTROL, SocketTransport::Tcp, MAX_UNREAD_PACKETS);
        move || {
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while is_streaming(&client_hostname) {
                let packet = match control_receiver.recv_header(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("Client disconnected. Timeout");
                            break;
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");
                        break;
                    }
                };

                match packet {
                    ClientControlPacket::PlayspaceSync(packet) => {
                        if !initial_settings.headset.tracking_ref_only {
                            let session_manager_lock = SESSION_MANAGER.read();
                            let config = &session_manager_lock.settings().headset;
                            ctx.tracking_manager
                                .write()
                                .recenter(&config.recentering_mode);

                            let area = packet.unwrap_or(Vec2::new(2.0, 2.0));
                            let wh = area.x * area.y;
                            if wh.is_finite() && wh > 0.0 {
                                info!("Received new playspace with size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(area))
                                    .ok();
                            } else {
                                warn!("Received invalid playspace size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(Vec2::new(2.0, 2.0)))
                                    .ok();
                            }
                        }
                    }
                    ClientControlPacket::RequestIdr => {
                        if let Some(config) = ctx.decoder_config.lock().clone() {
                            control_sender
                                .lock()
                                .send_header(&ServerControlPacket::DecoderConfig(config))
                                .ok();
                        }
                        ctx.events_sender.send(ServerCoreEvent::RequestIDR).ok();
                    }
                    ClientControlPacket::LocalViewParams(params) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::LocalViewParams(params))
                            .ok();
                    }
                    ClientControlPacket::Battery(packet) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::Battery(packet.clone()))
                            .ok();

                        if let Some(stats) = &mut *ctx.statistics_manager.write() {
                            stats.report_battery(
                                packet.device_id,
                                packet.gauge_value,
                                packet.is_plugged,
                            );
                        }
                    }
                    ClientControlPacket::Buttons(entries) => {
                        {
                            let session_manager_lock = SESSION_MANAGER.read();
                            if session_manager_lock
                                .settings()
                                .extra
                                .logging
                                .log_button_presses
                            {
                                alvr_events::send_event(EventType::Buttons(
                                    entries
                                        .iter()
                                        .map(|e| ButtonEvent {
                                            path: BUTTON_INFO.get(&e.path_id).map_or_else(
                                                || format!("Unknown (ID: {:#16x})", e.path_id),
                                                |info| info.path.to_owned(),
                                            ),
                                            value: e.value,
                                        })
                                        .collect(),
                                ));
                            }
                        }

                        if let Some(manager) = &mut controller_button_mapping_manager {
                            let button_entries = entries
                                .iter()
                                .flat_map(|entry| manager.map_button(entry))
                                .collect::<Vec<_>>();

                            if !button_entries.is_empty() {
                                ctx.events_sender
                                    .send(ServerCoreEvent::Buttons(button_entries))
                                    .ok();
                            }
                        };
                    }
                    ClientControlPacket::ActiveInteractionProfile { input_ids, .. } => {
                        controller_button_mapping_manager = if let Switch::Enabled(config) =
                            &SESSION_MANAGER.read().settings().headset.controllers
                        {
                            if let Some(mappings) = &config.button_mappings {
                                Some(ButtonMappingManager::new_manual(mappings))
                            } else {
                                controllers_emulation_mode.as_ref().map(|emulation_mode| {
                                    ButtonMappingManager::new_automatic(
                                        &input_ids,
                                        emulation_mode,
                                        &config.button_mapping_config,
                                    )
                                })
                            }
                        } else {
                            None
                        };
                    }
                    ClientControlPacket::Log { level, message } => {
                        info!("Client {client_hostname}: [{level:?}] {message}")
                    }
                    ClientControlPacket::KeepAlive | ClientControlPacket::StreamReady => (),
                    ClientControlPacket::ProximityState(headset_is_worn) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::ProximityState(headset_is_worn))
                            .ok();
                    }
                    ClientControlPacket::Reserved(payload) => {
                        if let Some(thermal) = ThermalStatePayload::from_reserved_str(&payload) {
                            info!(
                                "Client {client_hostname} thermal state update: {} (source: {})",
                                thermal.status,
                                thermal.source.as_deref().unwrap_or("unknown"),
                            );
                            ctx.bitrate_manager
                                .lock()
                                .report_thermal_status(thermal.status);
                        }
                    }
                    ClientControlPacket::ReservedBuffer(_) => (),
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }

            disconnect_notif.notify_one()
        }
    });

    // ---------- SOCKET POLLERS ----------

    let (mut tcp_poller, maybe_udp_poller) = socket.into_pollers();
    let tcp_receive_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let client_hostname = client_hostname.clone();
        move || {
            while is_streaming(&client_hostname) {
                match tcp_poller.poll() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");

                        disconnect_notif.notify_one();

                        return;
                    }
                }
            }
        }
    });
    let maybe_udp_receive_thread = maybe_udp_poller.map(|mut udp_poller| {
        thread::spawn({
            let client_hostname = client_hostname.clone();
            move || {
                while is_streaming(&client_hostname) {
                    match udp_poller.poll() {
                        Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                        Err(e) => warn!("UDP receive error: {e}"),
                    }
                }
            }
        })
    });

    let lifecycle_check_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let client_hostname = client_hostname.clone();
        move || {
            while SESSION_MANAGER
                .read()
                .client_list()
                .get(&client_hostname)
                .is_some_and(|c| c.connection_state == ConnectionState::Streaming)
                && *lifecycle_state.read() == LifecycleState::Resumed
            {
                thread::sleep(STREAMING_RECV_TIMEOUT);
            }

            disconnect_notif.notify_one()
        }
    });

    if initial_settings.connection.enable_on_connect_script {
        let on_connect_script = FILESYSTEM_LAYOUT.get().map(|l| l.connect_script()).unwrap();
        info!(
            "Running on connect script (connect): {}",
            on_connect_script.display()
        );
        if let Err(e) = Command::new(&on_connect_script)
            .env("ACTION", "connect")
            .spawn()
        {
            warn!("Failed to run connect script: {e}");
        }
    }
    if initial_settings.extra.capture.startup_video_recording {
        info!("Creating recording file");
        crate::create_recording_file(&ctx, session_manager_lock.settings());
    }

    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Streaming),
    );

    ctx.events_sender
        .send(ServerCoreEvent::ClientConnected(
            ServerNegotiatedStreamingConfig {
                transcoding_view_resolution,
                emulated_headset_view_resolution: transcoding_view_resolution,
                refresh_rate: fps as _,
                foveated_encoding,
                codec,
                h264_profile: encoder_profile,
                use_10bit_encoder: enable_10_bits_encoding,
                encoding_gamma,
                enable_hdr,
            },
        ))
        .ok();

    dbg_connection!("connection_pipeline: Threads initialized; unlocking streams");
    alvr_common::wait_rwlock(&disconnect_notif, &mut session_manager_lock);
    dbg_connection!("connection_pipeline: Begin connection shutdown");

    // This requests shutdown from threads
    *ctx.video_channel_sender.lock() = None;
    *ctx.haptics_sender.lock() = None;
    *ctx.control_sender.lock() = None;

    *ctx.video_recording_file.lock() = None;

    session_manager_lock.update_client_connections(
        client_hostname,
        ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
    );

    let enable_on_disconnect_script = session_manager_lock
        .settings()
        .connection
        .enable_on_disconnect_script;
    if enable_on_disconnect_script {
        let on_disconnect_script = FILESYSTEM_LAYOUT
            .get()
            .map(|l| l.disconnect_script())
            .unwrap();
        info!(
            "Running on disconnect script (disconnect): {}",
            on_disconnect_script.display()
        );
        if let Err(e) = Command::new(&on_disconnect_script)
            .env("ACTION", "disconnect")
            .spawn()
        {
            warn!("Failed to run disconnect script: {e}");
        }
    }

    // Allow threads to shutdown correctly
    drop(session_manager_lock);

    // Ensure shutdown of threads
    dbg_connection!("connection_pipeline: Shutdown threads");
    video_send_thread.join().ok();
    #[cfg(not(target_os = "linux"))]
    game_audio_thread.join().ok();
    #[cfg(not(target_os = "linux"))]
    microphone_thread.join().ok();
    #[cfg(target_os = "linux")]
    audio_thread.join().ok();
    tracking_receive_thread.join().ok();
    statistics_thread.join().ok();
    real_time_update_thread.join().ok();
    control_receive_thread.join().ok();
    tcp_receive_thread.join().ok();
    if let Some(thread) = maybe_udp_receive_thread {
        thread.join().ok();
    }
    keepalive_thread.join().ok();
    lifecycle_check_thread.join().ok();

    ctx.events_sender
        .send(ServerCoreEvent::ClientDisconnected)
        .ok();

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

#[cfg(test)]
mod direct_pin_tests {
    use super::*;
    use alvr_server_io::ServerSessionManager;
    use std::net::{SocketAddr, TcpListener};

    #[test]
    fn pairing_requires_pin_then_pc_trust_and_later_connects_without_pin() {
        let mut manager = ServerSessionManager::new(None);
        let pin = manager.session().pairing_pin.clone();
        let client_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 10, 226));
        let hostname = "1234.client.local.".to_owned();

        // 1. Unknown client checking status or trying to connect is asked for PIN.
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::CheckStatus {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PinRequired)
        );
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Connect {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PinRequired)
        );

        // 2. Wrong PIN is rejected without adding client.
        let wrong_pin = if pin == "000000" { "111111" } else { "000000" };
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Pair {
                    hostname: hostname.clone(),
                    display_name: "HUAWEI LYA-AL00".to_owned(),
                    pin: wrong_pin.to_owned(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidPin)
        );
        assert!(manager.client_list().is_empty());

        // 3. Correct PIN adds client as untrusted (PendingTrust -> triggers PC Trust popup).
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Pair {
                    hostname: hostname.clone(),
                    display_name: "HUAWEI LYA-AL00".to_owned(),
                    pin: pin.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
        );
        let pending = manager.client_list().get(&hostname).unwrap();
        assert!(!pending.trusted);
        assert_eq!(pending.display_name, "HUAWEI LYA-AL00");
        assert_eq!(pending.current_ip, Some(client_ip));

        // While still untrusted, CheckStatus & Connect report PendingTrust.
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::CheckStatus {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
        );
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Connect {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
        );

        // 4. PC user clicks "Trust", and even if PC later rotates the PIN...
        manager.update_client_connections(hostname.clone(), ClientConnectionsAction::Trust);
        manager.session_mut().pairing_pin = wrong_pin.to_owned();

        // 5. Client now checks as Accepted and connects directly WITHOUT needing any PIN!
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::CheckStatus {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::Accepted)
        );
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Connect {
                    hostname: hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::StartStream {
                hostname: hostname.clone(),
            }
        );

        // Active client connecting again returns AlreadyConnected.
        assert_eq!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Connect { hostname },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::AlreadyConnected)
        );
    }

    fn unwrap_con<T>(res: ConResult<T>) -> T {
        match res {
            Ok(value) => value,
            Err(ConnectionError::TryAgain(err)) => panic!("unexpected TryAgain: {err}"),
            Err(ConnectionError::Other(err)) => panic!("unexpected ConnectionError: {err}"),
        }
    }

    #[test]
    fn direct_handshake_roundtrip_over_loopback_tcp() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = thread::spawn(move || {
            let mut manager = ServerSessionManager::new(None);
            manager.session_mut().pairing_pin = "482913".to_owned();

            // 1st: CheckStatus -> PinRequired
            // 2nd: Pair (wrong PIN) -> InvalidPin
            // 3rd: Pair (right PIN) -> PendingTrust
            // (PC clicks Trust)
            // 4th: Connect (no PIN) -> Accepted
            for step in 0..4 {
                let (mut server_conn, peer_ip) = unwrap_con(HandshakeConnection::connect_to(
                    Duration::from_secs(2),
                    alvr_sockets::PeerType::DirectClient(&listener),
                ));
                let req =
                    unwrap_con(server_conn.recv::<DirectConnectRequest>(Duration::from_secs(2)));
                let resp = match process_direct_connect_request(&mut manager, &req, peer_ip) {
                    DirectConnectAction::ReplyOnly(resp) => resp,
                    DirectConnectAction::StartStream { .. } => DirectConnectResponse::Accepted,
                };
                server_conn.send(&resp).unwrap();
                if step == 2 {
                    manager.update_client_connections(
                        "9999.client.local.".to_owned(),
                        ClientConnectionsAction::Trust,
                    );
                }
            }
        });

        let send_req = |req: DirectConnectRequest| -> DirectConnectResponse {
            let (mut conn, _) = unwrap_con(HandshakeConnection::connect_direct(
                Duration::from_secs(2),
                Duration::from_secs(2),
                addr,
            ));
            conn.send(&req).unwrap();
            unwrap_con(conn.recv::<DirectConnectResponse>(Duration::from_secs(2)))
        };

        assert_eq!(
            send_req(DirectConnectRequest::CheckStatus {
                hostname: "9999.client.local.".to_owned(),
            }),
            DirectConnectResponse::PinRequired
        );
        assert_eq!(
            send_req(DirectConnectRequest::Pair {
                hostname: "9999.client.local.".to_owned(),
                display_name: "HUAWEI Mate 20 Pro".to_owned(),
                pin: "000000".to_owned(),
            }),
            DirectConnectResponse::InvalidPin
        );
        assert_eq!(
            send_req(DirectConnectRequest::Pair {
                hostname: "9999.client.local.".to_owned(),
                display_name: "HUAWEI Mate 20 Pro".to_owned(),
                pin: "482913".to_owned(),
            }),
            DirectConnectResponse::PendingTrust
        );
        assert_eq!(
            send_req(DirectConnectRequest::Connect {
                hostname: "9999.client.local.".to_owned(),
            }),
            DirectConnectResponse::Accepted
        );

        server_thread.join().unwrap();
    }

    #[test]
    fn rejects_oversized_hostname_and_display_name() {
        let mut manager = ServerSessionManager::new(None);
        let pin = manager.session().pairing_pin.clone();
        let client_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

        let long_hostname = "a".repeat(MAX_DIRECT_HOSTNAME_LEN + 1);
        assert!(matches!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::CheckStatus {
                    hostname: long_hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(_))
        ));
        assert!(matches!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Connect {
                    hostname: long_hostname.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(_))
        ));
        assert!(matches!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Pair {
                    hostname: long_hostname,
                    display_name: "Valid Name".to_owned(),
                    pin: pin.clone(),
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(_))
        ));

        let long_display_name = "b".repeat(MAX_DIRECT_DISPLAY_NAME_LEN + 1);
        assert!(matches!(
            process_direct_connect_request(
                &mut manager,
                &DirectConnectRequest::Pair {
                    hostname: "1234.client.local.".to_owned(),
                    display_name: long_display_name,
                    pin,
                },
                client_ip,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(_))
        ));
        assert!(manager.client_list().is_empty());
    }

    #[test]
    fn pin_rate_limiter_locks_out_ip_and_recovers_while_trusted_clients_connect() {
        let mut manager = ServerSessionManager::new(None);
        manager.session_mut().pairing_pin = "482913".to_owned();

        // Pre-register a trusted client on the same IP to verify it is never blocked by PIN lockout.
        let trusted_hostname = "trusted.client.local.".to_owned();
        manager.update_client_connections(
            trusted_hostname.clone(),
            ClientConnectionsAction::AddIfMissing {
                trusted: true,
                manual_ips: vec![],
            },
        );

        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 10, 42));
        let start = Instant::now();
        let mut limiter = PinRateLimiter::new(
            PinRateLimiterConfig {
                attempt_window: Duration::from_secs(60),
                max_failures_per_ip: 3,
                ip_cooldown: Duration::from_secs(30),
                max_global_failures: 10,
                global_cooldown: Duration::from_secs(30),
                max_tracked_ips: 16,
            },
            start,
        );

        // First 3 wrong PIN attempts return InvalidPin.
        for i in 0..3 {
            let now = start + Duration::from_secs(i);
            assert_eq!(
                process_direct_connect_request_with_limiter(
                    &mut manager,
                    &DirectConnectRequest::Pair {
                        hostname: "attacker.client.local.".to_owned(),
                        display_name: "Attacker".to_owned(),
                        pin: "000000".to_owned(),
                    },
                    ip,
                    Some(&mut limiter),
                    now,
                ),
                DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidPin)
            );
        }

        // 4th attempt (even with the correct PIN!) is locked out with InvalidRequest + retry hint.
        let locked_now = start + Duration::from_secs(3);
        let locked_resp = process_direct_connect_request_with_limiter(
            &mut manager,
            &DirectConnectRequest::Pair {
                hostname: "attacker.client.local.".to_owned(),
                display_name: "Attacker".to_owned(),
                pin: "482913".to_owned(),
            },
            ip,
            Some(&mut limiter),
            locked_now,
        );
        assert!(matches!(
            locked_resp,
            DirectConnectAction::ReplyOnly(DirectConnectResponse::InvalidRequest(ref msg))
                if msg.contains("Retry in")
        ));

        // Meanwhile, an already-trusted client from the same IP still connects normally.
        assert_eq!(
            process_direct_connect_request_with_limiter(
                &mut manager,
                &DirectConnectRequest::Connect {
                    hostname: trusted_hostname,
                },
                ip,
                Some(&mut limiter),
                locked_now,
            ),
            DirectConnectAction::StartStream {
                hostname: "trusted.client.local.".to_owned(),
            }
        );

        // After cooldown elapses (3rd failure at t=2s + 30s cooldown = t=32s), pairing succeeds.
        let recovered_now = start + Duration::from_secs(33);
        assert_eq!(
            process_direct_connect_request_with_limiter(
                &mut manager,
                &DirectConnectRequest::Pair {
                    hostname: "new.client.local.".to_owned(),
                    display_name: "HUAWEI VR".to_owned(),
                    pin: "482913".to_owned(),
                },
                ip,
                Some(&mut limiter),
                recovered_now,
            ),
            DirectConnectAction::ReplyOnly(DirectConnectResponse::PendingTrust)
        );
    }

    #[test]
    fn pin_rate_limiter_global_lockout_and_bounded_memory_pruning() {
        let start = Instant::now();
        let mut limiter = PinRateLimiter::new(
            PinRateLimiterConfig {
                attempt_window: Duration::from_secs(60),
                max_failures_per_ip: 5,
                ip_cooldown: Duration::from_secs(60),
                max_global_failures: 4,
                global_cooldown: Duration::from_secs(20),
                max_tracked_ips: 3,
            },
            start,
        );

        // 4 failures from 4 distinct IPs trigger global lockout while keeping map bounded to 3.
        for octet in 1u8..=4 {
            let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, octet));
            let now = start + Duration::from_secs(octet as u64);
            assert!(limiter.check_allowed(ip, now).is_ok());
            limiter.record_failure(ip, now);
            assert!(limiter.per_ip.len() <= 3);
        }

        // A brand-new IP is now blocked by the global cooldown.
        let fresh_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99));
        assert!(
            limiter
                .check_allowed(fresh_ip, start + Duration::from_secs(5))
                .is_err()
        );

        // After global cooldown (last failure at t=4s + 20s = t=24s), fresh IP is allowed again.
        assert!(
            limiter
                .check_allowed(fresh_ip, start + Duration::from_secs(25))
                .is_ok()
        );

        // After attempt_window expires, all stale per-IP entries are pruned.
        assert!(
            limiter
                .check_allowed(fresh_ip, start + Duration::from_secs(120))
                .is_ok()
        );
        assert!(limiter.per_ip.is_empty());
    }

    #[test]
    fn oversized_frame_and_http_probe_fail_fast_over_loopback_tcp() {
        use std::io::Write;
        use std::net::TcpStream;

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = thread::spawn(move || {
            for _ in 0..2 {
                let (mut server_conn, _) = unwrap_con(HandshakeConnection::connect_to(
                    Duration::from_secs(2),
                    alvr_sockets::PeerType::DirectClient(&listener),
                ));
                let start = Instant::now();
                let res = server_conn
                    .recv_with_limit::<DirectConnectRequest, DIRECT_CONNECT_MAX_FRAME_SIZE>(
                        Duration::from_secs(2),
                    );
                assert!(matches!(res, Err(ConnectionError::Other(_))));
                assert!(start.elapsed() < Duration::from_millis(200));
            }
        });

        let mut probe_max = TcpStream::connect(addr).unwrap();
        probe_max.write_all(&u32::MAX.to_le_bytes()).unwrap();
        probe_max.flush().unwrap();

        let mut probe_http = TcpStream::connect(addr).unwrap();
        probe_http.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        probe_http.flush().unwrap();

        server_thread.join().unwrap();
    }

    #[test]
    fn stalled_peer_in_worker_pool_does_not_block_concurrent_valid_handshake() {
        use std::net::TcpStream;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        listener.set_nonblocking(false).expect("blocking listener");
        let addr = listener.local_addr().unwrap();

        let manager = Arc::new(Mutex::new(ServerSessionManager::new(None)));
        let pool = DirectConnectWorkerPool::new(2, {
            let manager = Arc::clone(&manager);
            move |(mut conn, peer_ip): (HandshakeConnection, IpAddr)| {
                let Ok(req) = conn
                    .recv_with_limit::<DirectConnectRequest, DIRECT_CONNECT_MAX_FRAME_SIZE>(
                        Duration::from_millis(400),
                    )
                else {
                    return;
                };
                let resp = match process_direct_connect_request(&mut manager.lock(), &req, peer_ip)
                {
                    DirectConnectAction::ReplyOnly(resp) => resp,
                    DirectConnectAction::StartStream { .. } => DirectConnectResponse::Accepted,
                };
                let _ = conn.send(&resp);
            }
        });

        let stop = Arc::new(AtomicBool::new(false));
        let accept_thread = thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                // Accept 2 connections: first stalls, second is a valid CheckStatus request.
                for _ in 0..2 {
                    let (conn, peer_ip) = unwrap_con(HandshakeConnection::connect_to(
                        Duration::from_secs(2),
                        alvr_sockets::PeerType::DirectClient(&listener),
                    ));
                    assert!(pool.try_dispatch((conn, peer_ip)).is_ok());
                }
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(10));
                }
                pool.shutdown();
            }
        });

        // 1. Open a stalled TCP connection that never sends any bytes.
        let _stalled = TcpStream::connect(addr).unwrap();
        thread::sleep(Duration::from_millis(20));

        // 2. Immediately perform a valid handshake concurrently; it must complete far faster
        //    than the stalled peer's 400ms read timeout.
        let start = Instant::now();
        let (mut valid_client, _) = unwrap_con(HandshakeConnection::connect_direct(
            Duration::from_secs(1),
            Duration::from_secs(1),
            addr,
        ));
        valid_client
            .send(&DirectConnectRequest::CheckStatus {
                hostname: "valid.client.local.".to_owned(),
            })
            .unwrap();
        let resp: DirectConnectResponse = unwrap_con(valid_client.recv(Duration::from_secs(1)));
        assert_eq!(resp, DirectConnectResponse::PinRequired);
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "valid handshake was delayed by stalled peer: {:?}",
            start.elapsed()
        );

        stop.store(true, Ordering::Relaxed);
        accept_thread.join().unwrap();
    }

    #[test]
    fn worker_pool_saturation_drops_excess_connections_while_active_handshakes_complete() {
        use std::io::Read;
        use std::net::TcpStream;
        use std::sync::Barrier;

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();

        let workers_busy = Arc::new(Barrier::new(3)); // 2 workers + main test thread
        let release_workers = Arc::new(Barrier::new(3));
        let pool = DirectConnectWorkerPool::new(2, {
            let workers_busy = Arc::clone(&workers_busy);
            let release_workers = Arc::clone(&release_workers);
            move |(mut conn, _peer_ip): (HandshakeConnection, IpAddr)| {
                workers_busy.wait();
                release_workers.wait();
                let Ok(req) = conn
                    .recv_with_limit::<DirectConnectRequest, DIRECT_CONNECT_MAX_FRAME_SIZE>(
                        Duration::from_secs(2),
                    )
                else {
                    return;
                };
                if matches!(req, DirectConnectRequest::CheckStatus { .. }) {
                    let _ = conn.send(&DirectConnectResponse::PinRequired);
                }
            }
        });

        let dispatch_results = Arc::new(Mutex::new(Vec::new()));
        let accept_thread = thread::spawn({
            let dispatch_results = Arc::clone(&dispatch_results);
            move || {
                for _ in 0..3 {
                    let (conn, peer_ip) = unwrap_con(HandshakeConnection::connect_to(
                        Duration::from_secs(2),
                        alvr_sockets::PeerType::DirectClient(&listener),
                    ));
                    let accepted = pool.try_dispatch((conn, peer_ip)).is_ok();
                    dispatch_results.lock().push(accepted);
                }
                pool
            }
        });

        // Saturate both worker slots.
        let (mut active1, _) = unwrap_con(HandshakeConnection::connect_direct(
            Duration::from_secs(1),
            Duration::from_secs(2),
            addr,
        ));
        let (mut active2, _) = unwrap_con(HandshakeConnection::connect_direct(
            Duration::from_secs(1),
            Duration::from_secs(2),
            addr,
        ));
        workers_busy.wait();

        // 3rd simultaneous connection exceeds worker capacity and must be dropped/closed promptly.
        let mut excess = TcpStream::connect(addr).unwrap();
        excess
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut buf = [0u8; 1];
        let excess_read = excess.read(&mut buf);
        assert!(
            matches!(excess_read, Ok(0)) || excess_read.is_err(),
            "excess connection should be closed immediately when worker pool is saturated"
        );

        // Release the two active workers and confirm both valid handshakes complete normally.
        release_workers.wait();
        for client in [&mut active1, &mut active2] {
            client
                .send(&DirectConnectRequest::CheckStatus {
                    hostname: "active.client.local.".to_owned(),
                })
                .unwrap();
            let resp: DirectConnectResponse = unwrap_con(client.recv(Duration::from_secs(2)));
            assert_eq!(resp, DirectConnectResponse::PinRequired);
        }

        let pool = accept_thread.join().unwrap();
        assert_eq!(*dispatch_results.lock(), vec![true, true, false]);
        pool.shutdown();
    }
}

mod bitrate;
mod c_api;
mod connection;
mod hand_gestures;
mod haptics;
mod input_mapping;
mod logging_backend;
mod sockets;
mod statistics;
mod tracking;
mod web_server;

pub use c_api::*;
pub use connection::align_foveation_center_shift;
pub use logging_backend::init_logging;
pub use tracking::HandType;

use crate::connection::VideoPacket;
use alvr_common::{
    AlvrFoveatedEncodingParams, ConnectionState, DEVICE_ID_TO_PATH, DeviceMotion, LifecycleState,
    Pose, ViewParams, dbg_server_core, error,
    glam::{Quat, UVec2, Vec2},
    parking_lot::{Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use alvr_events::{EventType, HapticsEvent};
use alvr_filesystem as afs;
use alvr_packets::{
    BatteryInfo, ButtonEntry, ClientConnectionsAction, DecoderInitializationConfig, Haptics,
    ServerControlPacket, VideoPacketHeader,
};
use alvr_server_io::ServerSessionManager;
use alvr_session::{CodecType, H264Profile, OpenvrProperty, Settings, SteamvrHmdInitConfig};
use alvr_sockets::StreamSender;
use bitrate::{BitrateManager, DynamicEncoderParams};
use statistics::StatisticsManager;
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs::File,
    io::Write,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::broadcast};
use tracking::TrackingManager;

static FILESYSTEM_LAYOUT: OnceLock<afs::Layout> = OnceLock::new();

// This is lazily initialized when initializing logging or ServerCoreContext. So FILESYSTEM_LAYOUT
// needs to be initialized first using initialize_environment().
// NB: this must remain a global because only one instance should exist for the whole application
// execution time.
static SESSION_MANAGER: LazyLock<RwLock<ServerSessionManager>> = LazyLock::new(|| {
    RwLock::new(ServerSessionManager::new(
        FILESYSTEM_LAYOUT.get().map(|l| l.session()),
    ))
});

pub fn initialize_environment(layout: afs::Layout) {
    FILESYSTEM_LAYOUT.set(layout).unwrap();

    // This ensures that the session is written to disk
    SESSION_MANAGER.write().session_mut();
}

pub struct ServerNegotiatedStreamingConfig {
    pub transcoding_view_resolution: UVec2,
    pub emulated_headset_view_resolution: UVec2,
    pub refresh_rate: f32,
    pub foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    pub codec: CodecType,
    pub h264_profile: H264Profile,
    pub use_10bit_encoder: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
}

pub enum ServerCoreEvent {
    SetOpenvrProperty {
        device_id: u64,
        prop: OpenvrProperty,
    },
    ClientConnected(ServerNegotiatedStreamingConfig),
    ClientDisconnected,
    Battery(BatteryInfo),
    PlayspaceSync(Vec2),
    LocalViewParams([ViewParams; 2]), // In relation to head
    Tracking {
        poll_timestamp: Duration,
    },
    Buttons(Vec<ButtonEntry>), // Note: this is after mapping
    RequestIDR,
    CaptureFrame,
    GameRenderLatencyFeedback(Duration), // only used for SteamVR
    ShutdownPending,
    RestartPending,
    ProximityState(bool),
}

pub struct ConnectionContext {
    events_sender: mpsc::Sender<ServerCoreEvent>,
    statistics_manager: RwLock<Option<StatisticsManager>>,
    bitrate_manager: Mutex<BitrateManager>,
    tracking_manager: RwLock<TrackingManager>,
    decoder_config: Mutex<Option<DecoderInitializationConfig>>,
    control_sender: Mutex<Option<Arc<Mutex<StreamSender<ServerControlPacket>>>>>,
    video_mirror_sender: Mutex<Option<broadcast::Sender<Vec<u8>>>>,
    video_recording_file: Mutex<Option<File>>,
    connection_threads: Mutex<Vec<JoinHandle<()>>>,
    clients_to_be_removed: Mutex<HashSet<String>>,
    video_channel_sender: Mutex<Option<SyncSender<VideoPacket>>>,
    haptics_sender: Mutex<Option<StreamSender<Haptics>>>,
    stream_corrupted: AtomicBool,
    enforce_idr_recovery: AtomicBool,
}

fn is_huawei_vr_glass_platform(platform_string: &str) -> bool {
    platform_string == alvr_system_info::Platform::HuaweiVrGlass.to_string()
}

impl ConnectionContext {
    pub(crate) fn set_client_platform(&self, platform_string: &str) {
        self.enforce_idr_recovery.store(
            is_huawei_vr_glass_platform(platform_string),
            Ordering::SeqCst,
        );
    }

    pub(crate) fn start_video_session(&self, video_channel_sender: SyncSender<VideoPacket>) {
        let mut sender_guard = self.video_channel_sender.lock();
        self.stream_corrupted.store(true, Ordering::SeqCst);
        *sender_guard = Some(video_channel_sender);
    }

    pub(crate) fn reset_video_session(&self) {
        let mut sender_guard = self.video_channel_sender.lock();
        *sender_guard = None;
        self.stream_corrupted.store(true, Ordering::SeqCst);
        self.enforce_idr_recovery.store(false, Ordering::SeqCst);
    }

    pub(crate) fn on_client_request_idr(
        &self,
        send_decoder_config: impl FnOnce(DecoderInitializationConfig),
    ) {
        self.stream_corrupted.store(true, Ordering::SeqCst);
        if let Some(config) = self.decoder_config.lock().clone() {
            send_decoder_config(config);
        }
        self.events_sender.send(ServerCoreEvent::RequestIDR).ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn send_video_nal_to_sender(
        &self,
        sender: &SyncSender<VideoPacket>,
        timestamp: Duration,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        is_idr: bool,
        nal_buffer: Vec<u8>,
        avoid_video_glitching: bool,
    ) {
        let buffer_size = nal_buffer.len();
        let suppress_orphan_p_frames =
            avoid_video_glitching || self.enforce_idr_recovery.load(Ordering::SeqCst);
        let should_send =
            is_idr || !self.stream_corrupted.load(Ordering::SeqCst) || !suppress_orphan_p_frames;

        if should_send {
            if let Some(mirror_sender) = &*self.video_mirror_sender.lock() {
                mirror_sender.send(nal_buffer.clone()).ok();
            }

            if let Some(file) = &mut *self.video_recording_file.lock() {
                file.write_all(&nal_buffer).ok();
            }

            match sender.try_send(VideoPacket {
                header: VideoPacketHeader {
                    timestamp,
                    global_view_params,
                    foveation_center_shifts,
                    is_idr,
                },
                payload: nal_buffer,
            }) {
                Ok(()) => {
                    if is_idr {
                        self.stream_corrupted.store(false, Ordering::SeqCst);
                    }

                    if let Some(stats) = &mut *self.statistics_manager.write() {
                        let encoder_latency = stats.report_frame_encoded(timestamp, buffer_size);

                        self.bitrate_manager.lock().report_frame_encoded(
                            timestamp,
                            encoder_latency,
                            buffer_size,
                        );
                    }
                }
                Err(TrySendError::Full(_)) => {
                    self.stream_corrupted.store(true, Ordering::SeqCst);
                    self.events_sender.send(ServerCoreEvent::RequestIDR).ok();
                    warn!("Dropping video packet. Reason: Can't push to network");
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        } else {
            warn!("Dropping video packet. Reason: Waiting for IDR frame");
        }
    }
}

pub fn create_recording_file(connection_context: &ConnectionContext, settings: &Settings) {
    let codec = connection_context
        .decoder_config
        .lock()
        .as_ref()
        .map(|config| config.codec)
        .unwrap_or(settings.video.preferred_codec);
    let ext = match codec {
        CodecType::H264 => "h264",
        CodecType::Hevc => "h265",
        CodecType::AV1 => "av1",
    };

    let path = FILESYSTEM_LAYOUT.get().unwrap().log_dir.join(format!(
        "recording.{}.{ext}",
        chrono::Local::now().format("%F.%H-%M-%S")
    ));

    match File::create(path) {
        Ok(mut file) => {
            if let Some(config) = &*connection_context.decoder_config.lock() {
                file.write_all(&config.config_buffer).ok();
            }

            *connection_context.video_recording_file.lock() = Some(file);

            connection_context
                .events_sender
                .send(ServerCoreEvent::RequestIDR)
                .ok();
        }
        Err(e) => {
            error!("Failed to record video on disk: {e}");
        }
    }
}

pub fn notify_restart_driver() {
    if sysinfo::System::new_all()
        .processes_by_name(OsStr::new(&afs::dashboard_fname()))
        .next()
        .is_some()
    {
        alvr_events::send_event(EventType::ServerRequestsSelfRestart);
    } else {
        error!("Cannot restart SteamVR. No dashboard process found on local device.");
    }
}

pub fn settings() -> Settings {
    SESSION_MANAGER.read().settings().clone()
}

pub fn steamvr_hmd_init_config() -> SteamvrHmdInitConfig {
    SESSION_MANAGER
        .read()
        .session()
        .steamvr_hmd_init_config
        .clone()
}

pub fn registered_button_set() -> HashSet<u64> {
    let session_manager = SESSION_MANAGER.read();
    if let Switch::Enabled(input_mapping) = &session_manager.settings().headset.controllers {
        input_mapping::registered_button_set(&input_mapping.emulation_mode)
    } else {
        HashSet::new()
    }
}

pub struct ServerCoreContext {
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    connection_context: Arc<ConnectionContext>,
    connection_thread: Arc<RwLock<Option<JoinHandle<()>>>>,
    webserver_runtime: Option<Runtime>,
}

impl ServerCoreContext {
    pub fn new() -> (Self, mpsc::Receiver<ServerCoreEvent>) {
        dbg_server_core!("Creating");

        if SESSION_MANAGER
            .read()
            .settings()
            .extra
            .logging
            .prefer_backtrace
        {
            unsafe { env::set_var("RUST_BACKTRACE", "1") };
        }

        SESSION_MANAGER.write().clean_client_list();

        let (events_sender, events_receiver) = mpsc::channel();

        // Create a temporary StatisticsManager until a headset connects
        let initial_settings = SESSION_MANAGER.read().settings().clone();
        let stats = StatisticsManager::new(
            initial_settings.connection.statistics_history_size,
            Duration::from_secs_f32(1.0 / 90.0),
            if let Switch::Enabled(config) = &initial_settings.headset.controllers {
                config.steamvr_pipeline_frames
            } else {
                0.0
            },
        );

        let connection_context = Arc::new(ConnectionContext {
            events_sender,
            statistics_manager: RwLock::new(Some(stats)),
            bitrate_manager: Mutex::new(BitrateManager::new(256, 60.0)),
            tracking_manager: RwLock::new(TrackingManager::new(
                initial_settings.connection.statistics_history_size,
            )),
            decoder_config: Mutex::new(None),
            control_sender: Mutex::new(None),
            video_mirror_sender: Mutex::new(None),
            video_recording_file: Mutex::new(None),
            connection_threads: Mutex::new(Vec::new()),
            clients_to_be_removed: Mutex::new(HashSet::new()),
            video_channel_sender: Mutex::new(None),
            haptics_sender: Mutex::new(None),
            stream_corrupted: AtomicBool::new(true),
            enforce_idr_recovery: AtomicBool::new(false),
        });

        let webserver_runtime = Runtime::new().unwrap();
        webserver_runtime.spawn({
            let connection_context = Arc::clone(&connection_context);
            async move { alvr_common::show_err(web_server::web_server(connection_context).await) }
        });

        (
            Self {
                lifecycle_state: Arc::new(RwLock::new(LifecycleState::StartingUp)),
                connection_context,
                connection_thread: Arc::new(RwLock::new(None)),
                webserver_runtime: Some(webserver_runtime),
            },
            events_receiver,
        )
    }

    pub fn start_connection(&self) {
        dbg_server_core!("start_connection");

        // Note: Idle state is not used on the server side
        *self.lifecycle_state.write() = LifecycleState::Resumed;

        let connection_context = Arc::clone(&self.connection_context);
        let lifecycle_state = Arc::clone(&self.lifecycle_state);
        *self.connection_thread.write() = Some(thread::spawn(move || {
            connection::discovery_loop(connection_context, lifecycle_state);
        }));
    }

    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        dbg_server_core!("get_device_motion: dev={device_id} sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_device_motion(device_id, sample_timestamp)
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        timestamp: Duration,
    ) -> Option<[Pose; 26]> {
        dbg_server_core!("get_hand_skeleton: hand={hand_type:?} ts={timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_hand_skeleton(hand_type, timestamp)
            .copied()
    }

    pub fn get_combined_eye_gaze(&self, sample_timestamp: Duration) -> Option<Quat> {
        dbg_server_core!("get_combined_eye_gaze: sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_combined_eye_gaze(sample_timestamp)
    }

    pub fn get_motion_to_photon_latency(&self) -> Duration {
        dbg_server_core!("get_motion_to_photon_latency");

        let latency = self
            .connection_context
            .statistics_manager
            .read()
            .as_ref()
            .map(|stats| stats.motion_to_photon_latency_average())
            .unwrap_or_default();

        let max_prediction =
            Duration::from_millis(SESSION_MANAGER.read().settings().headset.max_prediction_ms);

        if latency > max_prediction {
            warn!("Latency is too high. Clamping prediction");

            max_prediction
        } else {
            latency
        }
    }

    pub fn get_tracker_pose_time_offset(&self) -> Duration {
        dbg_server_core!("get_tracker_pose_time_offset");

        self.connection_context
            .statistics_manager
            .read()
            .as_ref()
            .map(|stats| stats.tracker_pose_time_offset())
            .unwrap_or_default()
    }

    pub fn send_haptics(&self, haptics: Haptics) {
        dbg_server_core!("send_haptics");

        let haptics_config = {
            let session_manager_lock = SESSION_MANAGER.read();

            if session_manager_lock.settings().extra.logging.log_haptics {
                alvr_events::send_event(EventType::Haptics(HapticsEvent {
                    path: DEVICE_ID_TO_PATH.get(&haptics.device_id).map_or_else(
                        || format!("Unknown (ID: {:#16x})", haptics.device_id),
                        |p| (*p).to_owned(),
                    ),
                    duration: haptics.duration,
                    frequency: haptics.frequency,
                    amplitude: haptics.amplitude,
                }))
            }

            session_manager_lock
                .settings()
                .headset
                .controllers
                .as_option()
                .and_then(|c| c.haptics.as_option().cloned())
        };

        if let (Some(config), Some(sender)) = (
            haptics_config,
            &mut *self.connection_context.haptics_sender.lock(),
        ) {
            sender
                .send_header(&haptics::map_haptics(&config, haptics))
                .ok();
        }
    }

    pub fn set_video_config_nals(&self, config_buffer: Vec<u8>, codec: CodecType) {
        dbg_server_core!("set_video_config_nals");

        let preferred_codec = SESSION_MANAGER.read().settings().video.preferred_codec;
        if codec != preferred_codec {
            if preferred_codec == CodecType::H264 && codec == CodecType::Hevc {
                warn!(
                    "Encoder initialized with {codec:?} instead of preferred {preferred_codec:?} \
                     (e.g. Intel VPL / Quick Sync H.264 -> HEVC override). Propagating {codec:?} \
                     decoder configuration to the client; Huawei VR Glass will bypass the \
                     HiSilicon H.264 decoder (OMX.hisi.video.decoder.avc) and use generic Android \
                     MediaCodec HEVC decoding. If decoding is unstable on your Huawei phone, \
                     enable 'Force software encoding' in Video -> Encoder -> Software (GPL build) \
                     to force H.264."
                );
            } else {
                warn!(
                    "Encoder initialized with {codec:?} instead of preferred {preferred_codec:?}. \
                     Propagating {codec:?} decoder configuration to the client."
                );
            }
        }

        if let Some(sender) = &*self.connection_context.video_mirror_sender.lock() {
            sender.send(config_buffer.clone()).ok();
        }

        if let Some(file) = &mut *self.connection_context.video_recording_file.lock() {
            file.write_all(&config_buffer).ok();
        }

        let new_config = DecoderInitializationConfig {
            codec,
            config_buffer,
            ext_str: String::new(),
        };
        let changed = {
            let mut decoder_config = self.connection_context.decoder_config.lock();
            let changed = decoder_config.as_ref().is_none_or(|prev| {
                prev.codec != new_config.codec
                    || prev.config_buffer != new_config.config_buffer
                    || prev.ext_str != new_config.ext_str
            });
            *decoder_config = Some(new_config.clone());
            changed
        };

        if changed
            && let Some(control_sender) = self.connection_context.control_sender.lock().clone()
        {
            control_sender
                .lock()
                .send_header(&ServerControlPacket::DecoderConfig(new_config))
                .ok();
        }
    }

    pub fn send_video_nal(
        &self,
        timestamp: Duration,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        is_idr: bool,
        nal_buffer: Vec<u8>,
    ) {
        dbg_server_core!("send_video_nal");

        static LAST_IDR_INSTANT: LazyLock<Mutex<Instant>> =
            LazyLock::new(|| Mutex::new(Instant::now()));

        if let Some(sender) = &*self.connection_context.video_channel_sender.lock() {
            let avoid_video_glitching = {
                let session_manager = SESSION_MANAGER.read();
                let settings = session_manager.settings();

                if let Switch::Enabled(config) = &settings.extra.capture.rolling_video_files
                    && Instant::now()
                        > *LAST_IDR_INSTANT.lock() + Duration::from_secs(config.duration_s)
                {
                    self.connection_context
                        .events_sender
                        .send(ServerCoreEvent::RequestIDR)
                        .ok();

                    if is_idr {
                        create_recording_file(&self.connection_context, settings);
                        *LAST_IDR_INSTANT.lock() = Instant::now();
                    }
                }

                settings.connection.avoid_video_glitching
            };

            self.connection_context.send_video_nal_to_sender(
                sender,
                timestamp,
                global_view_params,
                foveation_center_shifts,
                is_idr,
                nal_buffer,
                avoid_video_glitching,
            );
        }
    }

    pub fn get_dynamic_encoder_params(&self) -> Option<DynamicEncoderParams> {
        dbg_server_core!("get_dynamic_encoder_params");

        let pair = {
            let session_manager_lock = SESSION_MANAGER.read();
            self.connection_context
                .bitrate_manager
                .lock()
                .get_encoder_params(&session_manager_lock.settings().video.bitrate)
        };

        pair.map(|(params, stats)| {
            if let Some(stats_manager) = &mut *self.connection_context.statistics_manager.write() {
                stats_manager.report_throughput_stats(stats);
            }
            params
        })
    }

    pub fn report_composed(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_composed");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_composed(target_timestamp, offset);
        }
    }

    pub fn report_present(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_present");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_present(target_timestamp, offset);
        }

        let session_manager_lock = SESSION_MANAGER.read();
        self.connection_context
            .bitrate_manager
            .lock()
            .report_frame_present(
                &session_manager_lock
                    .settings()
                    .video
                    .bitrate
                    .adapt_to_framerate,
            );
    }

    pub fn duration_until_next_vsync(&self) -> Option<Duration> {
        dbg_server_core!("duration_until_next_vsync");

        self.connection_context
            .statistics_manager
            .write()
            .as_mut()
            .map(|stats| stats.duration_until_next_vsync())
    }
}

impl Drop for ServerCoreContext {
    fn drop(&mut self) {
        dbg_server_core!("Drop");

        // Invoke connection runtimes shutdown
        *self.lifecycle_state.write() = LifecycleState::ShuttingDown;

        dbg_server_core!("Setting clients as Disconnecting");
        {
            let mut session_manager_lock = SESSION_MANAGER.write();

            let hostnames = session_manager_lock
                .client_list()
                .iter()
                .filter(|&(_, info)| {
                    !matches!(
                        info.connection_state,
                        ConnectionState::Disconnected | ConnectionState::Disconnecting
                    )
                })
                .map(|(hostname, _)| hostname.clone())
                .collect::<Vec<_>>();

            for hostname in hostnames {
                session_manager_lock.update_client_connections(
                    hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
                );
            }
        }

        dbg_server_core!("Joining connection thread");
        if let Some(thread) = self.connection_thread.write().take() {
            thread.join().ok();
        }

        // apply openvr config for the next launch
        dbg_server_core!("Setting restart settings cache");
        {
            let mut session_manager_lock = SESSION_MANAGER.write();
            let new_steamvr_hmd_init_config = session_manager_lock
                .session()
                .steamvr_hmd_init_config
                .clone();
            let settings = session_manager_lock.session().to_settings();
            let new_hash =
                connection::compute_restart_settings_hash(&new_steamvr_hmd_init_config, &settings);
            let mut session = session_manager_lock.session_mut();
            session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
            session.restart_settings_hash = new_hash;
        }

        // todo: check if this is still needed
        while SESSION_MANAGER
            .read()
            .client_list()
            .iter()
            .any(|(_, info)| info.connection_state != ConnectionState::Disconnected)
        {
            thread::sleep(Duration::from_millis(100));
        }

        // Dropping the webserver runtime is bugged on linux and will prevent StemVR shutdown
        if !cfg!(target_os = "linux") {
            self.webserver_runtime.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_system_info::Platform;

    fn test_connection_context() -> (ConnectionContext, mpsc::Receiver<ServerCoreEvent>) {
        let (events_sender, events_receiver) = mpsc::channel();
        let ctx = ConnectionContext {
            events_sender,
            statistics_manager: RwLock::new(Some(StatisticsManager::new(
                16,
                Duration::from_secs_f32(1.0 / 70.0),
                0.0,
            ))),
            bitrate_manager: Mutex::new(BitrateManager::new(16, 70.0)),
            tracking_manager: RwLock::new(TrackingManager::new(16)),
            decoder_config: Mutex::new(None),
            control_sender: Mutex::new(None),
            video_mirror_sender: Mutex::new(None),
            video_recording_file: Mutex::new(None),
            connection_threads: Mutex::new(Vec::new()),
            clients_to_be_removed: Mutex::new(HashSet::new()),
            video_channel_sender: Mutex::new(None),
            haptics_sender: Mutex::new(None),
            stream_corrupted: AtomicBool::new(true),
            enforce_idr_recovery: AtomicBool::new(false),
        };
        (ctx, events_receiver)
    }

    fn send_test_nal(
        ctx: &ConnectionContext,
        ts_ms: u64,
        is_idr: bool,
        payload: Vec<u8>,
        avoid_video_glitching: bool,
    ) {
        if let Some(sender) = &*ctx.video_channel_sender.lock() {
            ctx.send_video_nal_to_sender(
                sender,
                Duration::from_millis(ts_ms),
                [ViewParams::DUMMY; 2],
                None,
                is_idr,
                payload,
                avoid_video_glitching,
            );
        }
    }

    fn count_idr_requests(events_receiver: &mpsc::Receiver<ServerCoreEvent>) -> usize {
        let mut count = 0;
        while let Ok(event) = events_receiver.try_recv() {
            if matches!(event, ServerCoreEvent::RequestIDR) {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn huawei_session_suppresses_orphan_p_frames_after_full_queue_until_idr_enqueued() {
        let (ctx, events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(1);

        ctx.set_client_platform(&Platform::HuaweiVrGlass.to_string());
        ctx.start_video_session(video_tx);

        // Initial IDR succeeds and marks stream healthy.
        send_test_nal(&ctx, 1, true, vec![1; 100], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let pkt = video_rx.try_recv().expect("initial IDR should be queued");
        assert!(pkt.header.is_idr);

        // Fill the 1-frame queue with P-frame #1.
        send_test_nal(&ctx, 2, false, vec![2; 50], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));

        // P-frame #2 hits TrySendError::Full -> marks stream corrupted and requests IDR.
        send_test_nal(&ctx, 3, false, vec![3; 60], false);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert_eq!(count_idr_requests(&events_rx), 1);

        // Drain the queued P-frame #1 so the queue has room again.
        let pkt = video_rx.try_recv().expect("P-frame #1 should be queued");
        assert_eq!(pkt.header.timestamp, Duration::from_millis(2));

        // Subsequent P-frame #3 must be suppressed before try_send even though queue is empty.
        send_test_nal(&ctx, 4, false, vec![4; 70], false);
        assert!(video_rx.try_recv().is_err());
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));

        // Next IDR succeeds, clears stream_corrupted, and allows subsequent P-frames.
        send_test_nal(&ctx, 5, true, vec![5; 120], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let pkt = video_rx.try_recv().expect("recovery IDR should be queued");
        assert!(pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(5));

        send_test_nal(&ctx, 6, false, vec![6; 40], false);
        let pkt = video_rx
            .try_recv()
            .expect("P-frame after recovery IDR should be queued");
        assert!(!pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(6));
    }

    #[test]
    fn dropped_idr_on_full_queue_keeps_stream_corrupted_and_requests_another_idr() {
        let (ctx, events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(1);

        ctx.set_client_platform(&Platform::HuaweiVrGlass.to_string());
        ctx.start_video_session(video_tx);

        // Occupy the single queue slot with an initial IDR.
        send_test_nal(&ctx, 1, true, vec![1; 100], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));

        // Next IDR overflows the full queue -> must stay corrupted and request another IDR.
        send_test_nal(&ctx, 2, true, vec![2; 110], false);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert_eq!(count_idr_requests(&events_rx), 1);

        // Drain the first packet; stream is still corrupted, so P-frame is dropped.
        let _ = video_rx.try_recv().unwrap();
        send_test_nal(&ctx, 3, false, vec![3; 50], false);
        assert!(video_rx.try_recv().is_err());

        // Another IDR while queue is still empty succeeds and clears stream_corrupted.
        send_test_nal(&ctx, 4, true, vec![4; 90], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let pkt = video_rx.try_recv().expect("retry IDR should be queued");
        assert_eq!(pkt.header.timestamp, Duration::from_millis(4));
    }

    #[test]
    fn disconnect_and_reconnect_resets_corruption_and_recomputes_platform_policy() {
        let (ctx, _events_rx) = test_connection_context();

        // Session 1: Huawei client becomes healthy after initial IDR.
        let (video_tx_1, video_rx_1) = mpsc::sync_channel(1);
        ctx.set_client_platform(&Platform::HuaweiVrGlass.to_string());
        ctx.start_video_session(video_tx_1);
        assert!(ctx.enforce_idr_recovery.load(Ordering::SeqCst));
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));

        send_test_nal(&ctx, 1, true, vec![1; 100], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let _ = video_rx_1.try_recv().unwrap();

        // Teardown resets stream_corrupted to true and clears enforce_idr_recovery.
        ctx.reset_video_session();
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert!(!ctx.enforce_idr_recovery.load(Ordering::SeqCst));

        // Session 2: Reconnect as Quest 3 -> starts corrupted with enforce_idr_recovery false.
        let (video_tx_2, video_rx_2) = mpsc::sync_channel(1);
        ctx.set_client_platform(&Platform::Quest3.to_string());
        ctx.start_video_session(video_tx_2);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert!(!ctx.enforce_idr_recovery.load(Ordering::SeqCst));

        // With avoid_video_glitching = false, Quest 3 can still forward P-frames.
        send_test_nal(&ctx, 2, false, vec![2; 50], false);
        assert!(video_rx_2.try_recv().is_ok());

        // Session 3: Reconnect as Huawei -> starts corrupted and gates P-frames until IDR.
        ctx.reset_video_session();
        let (video_tx_3, video_rx_3) = mpsc::sync_channel(1);
        ctx.set_client_platform(&Platform::HuaweiVrGlass.to_string());
        ctx.start_video_session(video_tx_3);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert!(ctx.enforce_idr_recovery.load(Ordering::SeqCst));

        send_test_nal(&ctx, 3, false, vec![3; 50], false);
        assert!(video_rx_3.try_recv().is_err());
    }

    #[test]
    fn dropped_and_idr_gated_frames_do_not_update_statistics_or_bitrate_history() {
        let (ctx, _events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(1);

        ctx.set_client_platform(&Platform::HuaweiVrGlass.to_string());
        ctx.start_video_session(video_tx);

        // Initial P-frame before first IDR is gated -> must not affect stats or bitrate history.
        send_test_nal(&ctx, 1, false, vec![1; 40], false);
        {
            let stats = ctx.statistics_manager.read();
            let stats = stats.as_ref().unwrap();
            assert_eq!(stats.video_packets_total(), 0);
            assert_eq!(stats.video_bytes_total(), 0);
            assert_eq!(ctx.bitrate_manager.lock().packet_bytes_history_len(), 0);
        }

        // Initial IDR succeeds (100 bytes) -> recorded once.
        send_test_nal(&ctx, 2, true, vec![2; 100], false);
        {
            let stats = ctx.statistics_manager.read();
            let stats = stats.as_ref().unwrap();
            assert_eq!(stats.video_packets_total(), 1);
            assert_eq!(stats.video_bytes_total(), 100);
            assert_eq!(ctx.bitrate_manager.lock().packet_bytes_history_len(), 1);
        }

        // Queue is still full (capacity 1): P-frame overflows -> must NOT be recorded.
        send_test_nal(&ctx, 3, false, vec![3; 75], false);
        {
            let stats = ctx.statistics_manager.read();
            let stats = stats.as_ref().unwrap();
            assert_eq!(stats.video_packets_total(), 1);
            assert_eq!(stats.video_bytes_total(), 100);
            assert_eq!(ctx.bitrate_manager.lock().packet_bytes_history_len(), 1);
        }

        // Drain queue; next P-frame is IDR-gated -> must NOT be recorded.
        let _ = video_rx.try_recv().unwrap();
        send_test_nal(&ctx, 4, false, vec![4; 60], false);
        {
            let stats = ctx.statistics_manager.read();
            let stats = stats.as_ref().unwrap();
            assert_eq!(stats.video_packets_total(), 1);
            assert_eq!(stats.video_bytes_total(), 100);
            assert_eq!(ctx.bitrate_manager.lock().packet_bytes_history_len(), 1);
        }

        // Recovery IDR succeeds (120 bytes) -> totals increment to 2 packets / 220 bytes.
        send_test_nal(&ctx, 5, true, vec![5; 120], false);
        {
            let stats = ctx.statistics_manager.read();
            let stats = stats.as_ref().unwrap();
            assert_eq!(stats.video_packets_total(), 2);
            assert_eq!(stats.video_bytes_total(), 220);
            assert_eq!(ctx.bitrate_manager.lock().packet_bytes_history_len(), 2);
        }
    }

    #[test]
    fn non_huawei_session_with_avoid_video_glitching_false_still_forwards_p_frames_after_drop() {
        let (ctx, events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(1);

        ctx.set_client_platform(&Platform::Quest3.to_string());
        ctx.start_video_session(video_tx);

        // Initial IDR fills queue.
        send_test_nal(&ctx, 1, true, vec![1; 100], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));

        // P-frame #1 overflows queue -> stream_corrupted = true, RequestIDR emitted.
        send_test_nal(&ctx, 2, false, vec![2; 50], false);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert_eq!(count_idr_requests(&events_rx), 1);

        // Drain initial IDR; with avoid_video_glitching = false, P-frame #2 is still forwarded.
        let _ = video_rx.try_recv().unwrap();
        send_test_nal(&ctx, 3, false, vec![3; 55], false);
        let pkt = video_rx.try_recv().expect(
            "non-Huawei session should still forward P-frame when avoid_video_glitching is false",
        );
        assert!(!pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(3));
        // Stream remains marked corrupted until an IDR succeeds.
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
    }

    #[test]
    fn client_request_idr_gates_p_frames_until_idr_when_avoid_video_glitching_enabled() {
        let (ctx, events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(4);

        ctx.set_client_platform(&Platform::Quest3.to_string());
        ctx.start_video_session(video_tx);

        let expected_config = DecoderInitializationConfig {
            codec: CodecType::H264,
            config_buffer: vec![0, 0, 0, 1, 0x67, 0x42],
            ext_str: String::new(),
        };
        *ctx.decoder_config.lock() = Some(expected_config.clone());

        // Initial IDR makes stream healthy.
        send_test_nal(&ctx, 1, true, vec![1; 100], true);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let _ = video_rx.try_recv().unwrap();

        // Client requests IDR -> marks stream corrupted, resends DecoderConfig, emits RequestIDR.
        let mut resent_configs = Vec::new();
        ctx.on_client_request_idr(|config| {
            // DecoderConfig must be sent before RequestIDR is emitted.
            assert_eq!(count_idr_requests(&events_rx), 0);
            resent_configs.push(config);
        });
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert_eq!(resent_configs.len(), 1);
        assert_eq!(resent_configs[0].codec, expected_config.codec);
        assert_eq!(
            resent_configs[0].config_buffer,
            expected_config.config_buffer
        );
        assert_eq!(count_idr_requests(&events_rx), 1);

        // Intervening P-frame must be dropped while awaiting IDR.
        send_test_nal(&ctx, 2, false, vec![2; 60], true);
        assert!(video_rx.try_recv().is_err());
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));

        // Next IDR is queued, clears stream_corrupted, and allows subsequent P-frames.
        send_test_nal(&ctx, 3, true, vec![3; 120], true);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let pkt = video_rx.try_recv().expect("recovery IDR should be queued");
        assert!(pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(3));

        send_test_nal(&ctx, 4, false, vec![4; 50], true);
        let pkt = video_rx
            .try_recv()
            .expect("P-frame after recovery IDR should be queued");
        assert!(!pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(4));
    }

    #[test]
    fn client_request_idr_preserves_p_frame_forwarding_for_non_huawei_when_avoid_video_glitching_disabled()
     {
        let (ctx, events_rx) = test_connection_context();
        let (video_tx, video_rx) = mpsc::sync_channel(4);

        ctx.set_client_platform(&Platform::Quest3.to_string());
        ctx.start_video_session(video_tx);

        // Initial IDR makes stream healthy.
        send_test_nal(&ctx, 1, true, vec![1; 100], false);
        assert!(!ctx.stream_corrupted.load(Ordering::SeqCst));
        let _ = video_rx.try_recv().unwrap();

        // Client requests IDR -> sets stream_corrupted and emits RequestIDR.
        let mut resent_count = 0;
        ctx.on_client_request_idr(|_| resent_count += 1);
        assert_eq!(resent_count, 0);
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
        assert_eq!(count_idr_requests(&events_rx), 1);

        // With avoid_video_glitching = false on non-Huawei, P-frames are still forwarded.
        send_test_nal(&ctx, 2, false, vec![2; 55], false);
        let pkt = video_rx
            .try_recv()
            .expect("P-frame should still be forwarded when avoid_video_glitching is false");
        assert!(!pkt.header.is_idr);
        assert_eq!(pkt.header.timestamp, Duration::from_millis(2));
        assert!(ctx.stream_corrupted.load(Ordering::SeqCst));
    }
}

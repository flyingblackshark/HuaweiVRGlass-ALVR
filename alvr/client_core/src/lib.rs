#![allow(
    non_upper_case_globals,
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::unseparated_literal_suffix
)]

mod c_api;
mod connection;
mod logging_backend;
mod sockets;
mod statistics;
mod storage;
mod thermal;

#[cfg(target_os = "android")]
mod audio;

#[cfg(any(target_os = "android", test))]
mod audio_buffer;

pub mod video_decoder;

use alvr_common::{
    ConnectionState, LifecycleState, ViewParams, dbg_client_core, error,
    glam::{UVec2, Vec2},
    parking_lot::{Mutex, RwLock},
    warn,
};
use alvr_packets::{
    BatteryInfo, ButtonEntry, ClientControlPacket, ClientStreamConfig, RealTimeConfig, TrackingData,
};
use alvr_session::CodecType;
use alvr_system_info::Platform;
use connection::{ConnectionContext, DecoderCallback};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};
use storage::Config;

pub use alvr_packets::DirectConnectResponse;
pub use connection::{check_direct_pairing_status, submit_direct_pairing_pin};
pub use logging_backend::init_logging;
pub use storage::{
    format_manual_server_addr, get_client_hostname, get_manual_server_address,
    parse_manual_server_addr, set_client_hostname, set_manual_server_address,
};
pub use thermal::{report_android_thermal_status, set_android_thermal_listener_registered};

pub enum ClientCoreEvent {
    UpdateHudMessage(String),
    StreamingStarted(Box<ClientStreamConfig>),
    StreamingStopped,
    Haptics {
        device_id: u64,
        duration: Duration,
        frequency: f32,
        amplitude: f32,
    },
    // Note: All subsequent DecoderConfig events should be ignored until reconnection
    DecoderConfig {
        codec: CodecType,
        config_nal: Vec<u8>,
    },
    RealTimeConfig(RealTimeConfig),
}

// Note: this struct may change without breaking network protocol changes
#[derive(Clone)]
pub struct ClientCapabilities {
    pub platform: Platform,
    pub default_view_resolution: UVec2,
    pub max_view_resolution: UVec2,
    pub refresh_rates: Vec<f32>,
    pub foveated_encoding: bool,
    pub encoder_high_profile: bool,
    pub encoder_10_bits: bool,
    pub encoder_av1: bool,
    pub prefer_10bit: bool,
    pub preferred_encoding_gamma: f32,
    pub prefer_hdr: bool,
}

#[derive(Clone, Copy)]
pub struct VideoFrameMetadata {
    pub view_params: [ViewParams; 2],
    /// If absent, reuse the previous centers or the negotiated centers before the first update.
    pub foveation_center_shifts: Option<[[f32; 2]; 2]>,
}

fn set_wifi_lock(enabled: bool) {
    #[cfg(target_os = "android")]
    alvr_system_info::set_wifi_lock(enabled);

    #[cfg(all(not(target_os = "android"), test))]
    tests::record_wifi_lock_transition(enabled);

    #[cfg(all(not(target_os = "android"), not(test)))]
    let _ = enabled;
}

pub struct ClientCoreContext {
    platform: Platform,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
    connection_context: Arc<ConnectionContext>,
    connection_thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl ClientCoreContext {
    /// On Android, requests microphone permission together with the additional permissions.
    #[cfg_attr(not(target_os = "android"), expect(unused_variables))]
    pub fn new(capabilities: ClientCapabilities, additional_permissions: Vec<&str>) -> Self {
        dbg_client_core!("Create");

        // Preserve user configuration (including manual_server_ip and hostname) across version updates.
        let mut config = Config::load();
        let mut config_changed = false;
        if config.protocol_id != alvr_common::protocol_id() {
            config.protocol_id = alvr_common::protocol_id();
            config_changed = true;
        }
        if storage::sync_connection_overrides_to_config(&mut config) {
            config_changed = true;
        }
        if config_changed {
            config.store();
        }

        #[cfg(target_os = "android")]
        {
            // Avoid popping a 2D Android runtime permission dialog on top of HuaweiVrActivity
            // while the VR Glass session is running, which pauses/stops the VR Activity.
            if !capabilities.platform.is_huawei() {
                let mut permissions = additional_permissions;
                permissions.push(alvr_system_info::MICROPHONE_PERMISSION);
                alvr_system_info::try_get_permissions(&permissions);
            }
        }

        let platform = capabilities.platform;

        let lifecycle_state = Arc::new(RwLock::new(LifecycleState::Idle));
        let event_queue = Arc::new(Mutex::new(VecDeque::new()));
        let connection_context = Arc::new(ConnectionContext::default());
        let connection_thread = thread::spawn({
            let lifecycle_state = Arc::clone(&lifecycle_state);
            let connection_context = Arc::clone(&connection_context);
            let event_queue = Arc::clone(&event_queue);
            move || {
                connection::connection_lifecycle_loop(
                    capabilities,
                    connection_context,
                    lifecycle_state,
                    event_queue,
                )
            }
        });

        Self {
            platform,
            lifecycle_state,
            event_queue,
            connection_context,
            connection_thread: Arc::new(Mutex::new(Some(connection_thread))),
        }
    }

    pub fn resume(&self) {
        dbg_client_core!("resume");

        set_wifi_lock(true);

        *self.lifecycle_state.write() = LifecycleState::Resumed;
    }

    pub fn pause(&self) {
        dbg_client_core!("pause");

        {
            let mut connection_state_lock = self.connection_context.state.write();

            *self.lifecycle_state.write() = LifecycleState::Idle;

            // We want to shutdown streaming when pausing. Use a bounded wait loop because
            // `wait_rwlock` unlocks `state` before parking on `Condvar`, creating a narrow
            // lost-wakeup window if `disconnected_notif.notify_all()` fires in between.
            while *connection_state_lock != ConnectionState::Disconnected {
                alvr_common::wait_rwlock_for(
                    &self.connection_context.disconnected_notif,
                    &mut connection_state_lock,
                    Duration::from_millis(25),
                );
            }
        }

        set_wifi_lock(false);
    }

    pub fn poll_event(&self) -> Option<ClientCoreEvent> {
        dbg_client_core!("poll_event");

        self.event_queue.lock().pop_front()
    }

    pub fn send_battery(&self, device_id: u64, gauge_value: f32, is_plugged: bool) {
        dbg_client_core!("send_battery");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::Battery(BatteryInfo {
                    device_id,
                    gauge_value,
                    is_plugged,
                }))
                .ok();
        }
    }

    pub fn send_playspace(&self, area: Option<Vec2>) {
        dbg_client_core!("send_playspace");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::PlayspaceSync(area))
                .ok();
        }
    }

    pub fn send_active_interaction_profile(
        &self,
        device_id: u64,
        profile_id: u64,
        input_ids: HashSet<u64>,
    ) {
        dbg_client_core!("send_active_interaction_profile");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::ActiveInteractionProfile {
                    device_id,
                    profile_id,
                    input_ids,
                })
                .ok();
        }
    }

    pub fn send_buttons(&self, entries: Vec<ButtonEntry>) {
        dbg_client_core!("send_buttons");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::Buttons(entries))
                .ok();
        }
    }

    // These must be in its local space, as if the head pose is in the origin.
    pub fn send_view_params(&self, views: [ViewParams; 2]) {
        dbg_client_core!("send_view_params");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::LocalViewParams(views))
                .ok();
        }
    }

    pub fn send_tracking(&self, data: TrackingData) {
        dbg_client_core!("send_tracking");

        if let Some(sender) = &mut *self.connection_context.tracking_sender.lock() {
            sender.send_header(&data).ok();

            if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
                stats.report_input_acquired(data.poll_timestamp);
            }
        }
    }

    pub fn send_proximity_state(&self, headset_is_worn: bool) {
        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send_header(&ClientControlPacket::ProximityState(headset_is_worn))
                .ok();
        }
    }

    pub fn get_total_prediction_offset(&self) -> Duration {
        dbg_client_core!("get_total_prediction_offset");

        if let Some(stats) = &*self.connection_context.statistics_manager.lock() {
            Duration::min(
                stats.average_total_pipeline_latency(),
                *self.connection_context.max_prediction.read(),
            )
        } else {
            Duration::ZERO
        }
    }

    /// The callback should return true if the frame was successfully submitted to the decoder
    pub fn set_decoder_input_callback(&self, callback: Box<DecoderCallback>) {
        dbg_client_core!("set_decoder_input_callback");

        {
            let mut cb = self.connection_context.decoder_callback.lock();
            self.connection_context
                .awaiting_decoder_idr
                .store(true, std::sync::atomic::Ordering::Release);
            *cb = Some(callback);
        }

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send_header(&ClientControlPacket::RequestIdr).ok();
        }
    }

    pub fn report_frame_decoded(&self, timestamp: Duration) {
        dbg_client_core!("report_frame_decoded");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_frame_decoded(timestamp);
        }
    }

    pub fn report_fatal_decoder_error(&self, error: &str) {
        error!("Fatal decoder error, restarting connection: {error}");

        // The connection loop observes changes on this value
        *self.connection_context.state.write() = ConnectionState::Disconnecting;
    }

    pub fn video_frame_metadata_for_timestamp(
        &self,
        timestamp: Duration,
    ) -> Option<VideoFrameMetadata> {
        self.connection_context
            .video_frame_metadata_queue
            .lock()
            .iter()
            .rev()
            .find_map(|(frame_timestamp, metadata)| {
                (*frame_timestamp == timestamp).then_some(*metadata)
            })
    }

    /// Returns metadata matching this decoded frame, if available.
    /// If no match is found, the caller can display the frame using its previous metadata.
    pub fn report_compositor_start(&self, timestamp: Duration) -> Option<VideoFrameMetadata> {
        dbg_client_core!("report_compositor_start");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_compositor_start(timestamp);
        }

        self.video_frame_metadata_for_timestamp(timestamp)
    }

    pub fn report_openxr_perf_settings(
        &self,
        domain: &str,
        sub_domain: &str,
        from_level: alvr_system_info::ThermalStatus,
        to_level: alvr_system_info::ThermalStatus,
    ) {
        dbg_client_core!("report_openxr_perf_settings");

        if let Some(alert) = self
            .connection_context
            .thermal_monitor
            .lock()
            .record_openxr_perf_settings(domain, sub_domain, from_level, to_level)
        {
            thermal::emit_thermal_alert(&self.connection_context.control_sender, alert);
        }
    }

    pub fn current_thermal_status(&self) -> alvr_system_info::ThermalStatus {
        self.connection_context
            .thermal_monitor
            .lock()
            .current_status()
    }

    pub fn report_submit(&self, timestamp: Duration, vsync_queue: Duration) {
        dbg_client_core!("report_submit");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            if !stats.report_submit(timestamp, vsync_queue) {
                return;
            }

            if let Some(sender) = &mut *self.connection_context.statistics_sender.lock() {
                if let Some(stats) = stats.summary(timestamp) {
                    sender.send_header(&stats).ok();
                } else {
                    warn!("Statistics summary not ready!");
                }
            }
        }
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }
}

impl Drop for ClientCoreContext {
    fn drop(&mut self) {
        dbg_client_core!("Drop");

        *self.lifecycle_state.write() = LifecycleState::ShuttingDown;

        if let Some(thread) = self.connection_thread.lock().take() {
            thread.join().ok();
        }

        set_wifi_lock(false);
    }
}

#[cfg(all(not(target_os = "android"), test))]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    static WIFI_LOCK_TRANSITIONS: LazyLock<Mutex<Vec<bool>>> = LazyLock::new(|| Mutex::new(vec![]));

    pub(super) fn record_wifi_lock_transition(enabled: bool) {
        WIFI_LOCK_TRANSITIONS.lock().push(enabled);
    }

    fn take_wifi_lock_transitions() -> Vec<bool> {
        std::mem::take(&mut *WIFI_LOCK_TRANSITIONS.lock())
    }

    fn test_capabilities() -> ClientCapabilities {
        ClientCapabilities {
            platform: Platform::HuaweiVrGlass,
            default_view_resolution: UVec2::new(1600, 1600),
            max_view_resolution: UVec2::new(1600, 1600),
            refresh_rates: vec![70.0],
            foveated_encoding: false,
            encoder_high_profile: true,
            encoder_10_bits: false,
            encoder_av1: false,
            prefer_10bit: false,
            preferred_encoding_gamma: 1.0,
            prefer_hdr: false,
        }
    }

    #[test]
    fn wifi_lock_is_bound_to_resume_pause_and_drop() {
        let _guard = TEST_LOCK.lock();
        take_wifi_lock_transitions();

        let ctx = ClientCoreContext::new(test_capabilities(), vec![]);
        assert!(
            take_wifi_lock_transitions().is_empty(),
            "ClientCoreContext::new must not acquire the Wi-Fi lock"
        );

        ctx.resume();
        assert_eq!(take_wifi_lock_transitions(), vec![true]);

        // Repeated resume calls request acquisition; WifiLockSlot handles idempotency.
        ctx.resume();
        assert_eq!(take_wifi_lock_transitions(), vec![true]);

        ctx.pause();
        assert_eq!(take_wifi_lock_transitions(), vec![false]);

        // Repeated pause calls remain safe.
        ctx.pause();
        assert_eq!(take_wifi_lock_transitions(), vec![false]);

        // Resuming again re-acquires the Wi-Fi lock.
        ctx.resume();
        assert_eq!(take_wifi_lock_transitions(), vec![true]);

        drop(ctx);
        assert_eq!(take_wifi_lock_transitions(), vec![false]);
    }

    #[test]
    fn pause_releases_wifi_lock_after_streaming_disconnects() {
        let _guard = TEST_LOCK.lock();
        take_wifi_lock_transitions();

        let lifecycle_state = Arc::new(RwLock::new(LifecycleState::Resumed));
        let connection_context = Arc::new(ConnectionContext::default());
        *connection_context.state.write() = ConnectionState::Streaming;

        let ctx = ClientCoreContext {
            platform: Platform::HuaweiVrGlass,
            lifecycle_state: Arc::clone(&lifecycle_state),
            event_queue: Arc::new(Mutex::new(VecDeque::new())),
            connection_context: Arc::clone(&connection_context),
            connection_thread: Arc::new(Mutex::new(None)),
        };

        let disconnect_handle = thread::spawn({
            let lifecycle_state = Arc::clone(&lifecycle_state);
            let connection_context = Arc::clone(&connection_context);
            move || {
                while *lifecycle_state.read() != LifecycleState::Idle {
                    thread::sleep(Duration::from_millis(5));
                }
                // Wi-Fi lock must not be released before streaming finishes disconnecting.
                assert!(WIFI_LOCK_TRANSITIONS.lock().is_empty());
                *connection_context.state.write() = ConnectionState::Disconnected;
                connection_context.disconnected_notif.notify_all();
            }
        });

        ctx.pause();
        disconnect_handle.join().unwrap();

        assert_eq!(
            *connection_context.state.read(),
            ConnectionState::Disconnected
        );
        assert_eq!(take_wifi_lock_transitions(), vec![false]);

        drop(ctx);
        assert_eq!(take_wifi_lock_transitions(), vec![false]);
    }
}

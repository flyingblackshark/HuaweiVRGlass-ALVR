use crate::logging_backend::LOG_CHANNEL_SENDER;
use alvr_common::{LogSeverity, debug, error, info, parking_lot::Mutex, warn};
use alvr_packets::{ClientControlPacket, ThermalStatePayload};
use alvr_sockets::StreamSender;
use alvr_system_info::ThermalStatus;
use std::{
    collections::{HashMap, VecDeque},
    sync::LazyLock,
    time::{Duration, Instant},
};

const DEFAULT_RECOVERY_HYSTERESIS: Duration = Duration::from_secs(15);
const MAX_PENDING_ANDROID_THERMAL_EVENTS: usize = 32;

#[derive(Default)]
struct AndroidThermalBridge {
    listener_registered: bool,
    latest_status: Option<ThermalStatus>,
    pending_transitions: VecDeque<ThermalStatus>,
}

impl AndroidThermalBridge {
    fn set_listener_registered(&mut self, registered: bool) {
        self.listener_registered = registered;
    }

    fn is_listener_registered(&self) -> bool {
        self.listener_registered
    }

    fn push_status(&mut self, status: ThermalStatus) {
        self.latest_status = Some(status);
        if self.pending_transitions.len() >= MAX_PENDING_ANDROID_THERMAL_EVENTS {
            self.pending_transitions.pop_front();
        }
        self.pending_transitions.push_back(status);
    }

    fn drain_pending(&mut self) -> Vec<ThermalStatus> {
        self.pending_transitions.drain(..).collect()
    }

    fn discard_pending(&mut self) {
        self.pending_transitions.clear();
    }

    fn latest_status(&self) -> Option<ThermalStatus> {
        self.latest_status
    }
}

static ANDROID_THERMAL_BRIDGE: LazyLock<Mutex<AndroidThermalBridge>> =
    LazyLock::new(|| Mutex::new(AndroidThermalBridge::default()));

pub fn set_android_thermal_listener_registered(registered: bool) {
    ANDROID_THERMAL_BRIDGE
        .lock()
        .set_listener_registered(registered);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn is_android_thermal_listener_registered() -> bool {
    ANDROID_THERMAL_BRIDGE.lock().is_listener_registered()
}

pub fn report_android_thermal_status(status: ThermalStatus) {
    ANDROID_THERMAL_BRIDGE.lock().push_status(status);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn drain_android_thermal_transitions() -> Vec<ThermalStatus> {
    ANDROID_THERMAL_BRIDGE.lock().drain_pending()
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn discard_pending_android_thermal_transitions() {
    ANDROID_THERMAL_BRIDGE.lock().discard_pending();
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn latest_android_thermal_status() -> Option<ThermalStatus> {
    ANDROID_THERMAL_BRIDGE.lock().latest_status()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThermalAlert {
    pub level: LogSeverity,
    pub message: String,
    pub status: ThermalStatus,
    pub source: String,
}

pub struct ThermalMonitor {
    recovery_hysteresis: Duration,
    last_android_status: Option<ThermalStatus>,
    last_android_escalation: Option<Instant>,
    last_openxr_levels: HashMap<(String, String), ThermalStatus>,
    last_openxr_escalations: HashMap<(String, String), Instant>,
}

impl Default for ThermalMonitor {
    fn default() -> Self {
        Self::with_recovery_hysteresis(DEFAULT_RECOVERY_HYSTERESIS)
    }
}

impl ThermalMonitor {
    pub fn with_recovery_hysteresis(recovery_hysteresis: Duration) -> Self {
        Self {
            recovery_hysteresis,
            last_android_status: None,
            last_android_escalation: None,
            last_openxr_levels: HashMap::new(),
            last_openxr_escalations: HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.last_android_status = None;
        self.last_android_escalation = None;
        self.last_openxr_levels.clear();
        self.last_openxr_escalations.clear();
    }

    pub fn current_status(&self) -> ThermalStatus {
        let android_status = self.last_android_status.unwrap_or(ThermalStatus::None);
        self.last_openxr_levels
            .values()
            .copied()
            .fold(android_status, ThermalStatus::max)
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn record_android_status(&mut self, status: ThermalStatus) -> Option<ThermalAlert> {
        self.record_android_status_at(status, Instant::now())
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn record_android_status_at(
        &mut self,
        status: ThermalStatus,
        now: Instant,
    ) -> Option<ThermalAlert> {
        if self.last_android_status == Some(status) {
            return None;
        }

        let previous = self.last_android_status;
        let previous_effective = previous.unwrap_or(ThermalStatus::None);

        if status > previous_effective {
            self.last_android_status = Some(status);
            if !status.is_elevated() {
                return None;
            }
            self.last_android_escalation = Some(now);
        } else {
            if !previous_effective.is_elevated() {
                self.last_android_status = Some(status);
                return None;
            }
            if self
                .last_android_escalation
                .is_some_and(|t| now.saturating_duration_since(t) < self.recovery_hysteresis)
            {
                return None;
            }
            self.last_android_status = Some(status);
        }

        let previous_label = previous
            .map(|level| level.to_string())
            .unwrap_or_else(|| "UNKNOWN".to_owned());

        Some(ThermalAlert {
            level: severity_for_status(status),
            message: format!(
                "[Thermal] Android thermal status transition: {previous_label} -> {status}"
            ),
            status: self.current_status(),
            source: "android".to_owned(),
        })
    }

    pub fn record_openxr_perf_settings(
        &mut self,
        domain: &str,
        sub_domain: &str,
        from_level: ThermalStatus,
        to_level: ThermalStatus,
    ) -> Option<ThermalAlert> {
        self.record_openxr_perf_settings_at(
            domain,
            sub_domain,
            from_level,
            to_level,
            Instant::now(),
        )
    }

    fn record_openxr_perf_settings_at(
        &mut self,
        domain: &str,
        sub_domain: &str,
        from_level: ThermalStatus,
        to_level: ThermalStatus,
        now: Instant,
    ) -> Option<ThermalAlert> {
        let key = (domain.to_owned(), sub_domain.to_owned());
        let previous = self.last_openxr_levels.get(&key).copied();
        if previous == Some(to_level) {
            return None;
        }

        let previous_effective = previous.unwrap_or(ThermalStatus::None);

        if to_level > previous_effective {
            self.last_openxr_levels.insert(key.clone(), to_level);
            if !to_level.is_elevated() {
                return None;
            }
            self.last_openxr_escalations.insert(key, now);
        } else {
            if !previous_effective.is_elevated() {
                self.last_openxr_levels.insert(key, to_level);
                return None;
            }
            if self
                .last_openxr_escalations
                .get(&key)
                .is_some_and(|t| now.saturating_duration_since(*t) < self.recovery_hysteresis)
            {
                return None;
            }
            self.last_openxr_levels.insert(key, to_level);
        }

        Some(ThermalAlert {
            level: severity_for_status(to_level),
            message: format!(
                "[Thermal] OpenXR PerfSettingsEXT ({domain}/{sub_domain}): {from_level} -> {to_level}"
            ),
            status: self.current_status(),
            source: format!("openxr:{domain}/{sub_domain}"),
        })
    }
}

fn severity_for_status(status: ThermalStatus) -> LogSeverity {
    if status >= ThermalStatus::Severe {
        LogSeverity::Error
    } else if status >= ThermalStatus::Moderate {
        LogSeverity::Warning
    } else {
        LogSeverity::Info
    }
}

pub fn emit_thermal_alert(
    control_sender: &Mutex<Option<StreamSender<ClientControlPacket>>>,
    alert: ThermalAlert,
) {
    match alert.level {
        LogSeverity::Error => error!("{}", alert.message),
        LogSeverity::Warning => warn!("{}", alert.message),
        LogSeverity::Info => info!("{}", alert.message),
        LogSeverity::Debug => debug!("{}", alert.message),
    }

    let already_mirrored = LOG_CHANNEL_SENDER
        .lock()
        .as_ref()
        .is_some_and(|data| alert.level >= data.filter_level);
    if let Some(sender) = &mut *control_sender.lock() {
        if !already_mirrored {
            sender
                .send_header(&ClientControlPacket::Log {
                    level: alert.level,
                    message: alert.message,
                })
                .ok();
        }

        let payload = ThermalStatePayload::new(alert.status, Some(alert.source));
        if let Ok(packet) = payload.to_reserved_packet() {
            sender.send_header(&packet).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_thermal_light_escalates_and_recovers_with_hysteresis() {
        let mut monitor = ThermalMonitor::with_recovery_hysteresis(Duration::from_secs(15));
        let t0 = Instant::now();
        assert_eq!(
            monitor.record_android_status_at(ThermalStatus::None, t0),
            None
        );

        // Escalation to LIGHT is immediate and emits a server alert.
        let light = monitor
            .record_android_status_at(ThermalStatus::Light, t0 + Duration::from_secs(5))
            .expect("LIGHT transition should alert");
        assert_eq!(light.level, LogSeverity::Info);
        assert_eq!(light.status, ThermalStatus::Light);
        assert_eq!(light.source, "android");
        assert!(light.message.contains("NONE -> LIGHT"));
        assert_eq!(monitor.current_status(), ThermalStatus::Light);

        // Repeated LIGHT is deduplicated.
        assert_eq!(
            monitor.record_android_status_at(ThermalStatus::Light, t0 + Duration::from_secs(10)),
            None
        );

        // Recovery to NONE within hysteresis window (< 15s since escalation at t=5s) is suppressed.
        assert_eq!(
            monitor.record_android_status_at(ThermalStatus::None, t0 + Duration::from_secs(15)),
            None
        );
        assert_eq!(monitor.current_status(), ThermalStatus::Light);

        // Recovery to NONE after hysteresis window (>= 15s since t=5s) emits an Info recovery alert.
        let recovered = monitor
            .record_android_status_at(ThermalStatus::None, t0 + Duration::from_secs(20))
            .expect("recovery from LIGHT to NONE after hysteresis should alert");
        assert_eq!(recovered.level, LogSeverity::Info);
        assert_eq!(recovered.status, ThermalStatus::None);
        assert!(recovered.message.contains("LIGHT -> NONE"));
        assert_eq!(monitor.current_status(), ThermalStatus::None);
    }

    #[test]
    fn android_thermal_transitions_escalate_recover_with_hysteresis() {
        let mut monitor = ThermalMonitor::with_recovery_hysteresis(Duration::from_secs(15));
        let t0 = Instant::now();
        let initial_light = monitor
            .record_android_status_at(ThermalStatus::Light, t0)
            .expect("initial LIGHT status should alert");
        assert_eq!(initial_light.level, LogSeverity::Info);
        assert_eq!(initial_light.status, ThermalStatus::Light);
        assert!(initial_light.message.contains("UNKNOWN -> LIGHT"));

        // Escalation to MODERATE is immediate.
        let alert = monitor
            .record_android_status_at(ThermalStatus::Moderate, t0 + Duration::from_secs(5))
            .expect("MODERATE transition should alert");
        assert_eq!(alert.level, LogSeverity::Warning);
        assert_eq!(alert.status, ThermalStatus::Moderate);
        assert!(alert.message.contains("LIGHT -> MODERATE"));

        // Repeated MODERATE is deduplicated.
        assert_eq!(
            monitor.record_android_status_at(ThermalStatus::Moderate, t0 + Duration::from_secs(10)),
            None
        );

        // Escalation to SEVERE is immediate and emits an Error alert.
        let alert = monitor
            .record_android_status_at(ThermalStatus::Severe, t0 + Duration::from_secs(15))
            .expect("SEVERE transition should alert");
        assert_eq!(alert.level, LogSeverity::Error);
        assert_eq!(alert.status, ThermalStatus::Severe);
        assert!(alert.message.contains("MODERATE -> SEVERE"));

        // Recovery within hysteresis window (< 15s since escalation at t=15s) is suppressed.
        assert_eq!(
            monitor.record_android_status_at(ThermalStatus::Light, t0 + Duration::from_secs(20)),
            None
        );
        assert_eq!(monitor.current_status(), ThermalStatus::Severe);

        // Recovery after hysteresis window (>= 15s since t=15s) emits an Info recovery transition.
        let recovery = monitor
            .record_android_status_at(ThermalStatus::Light, t0 + Duration::from_secs(30))
            .expect("recovery below MODERATE after hysteresis should emit transition");
        assert_eq!(recovery.level, LogSeverity::Info);
        assert_eq!(recovery.status, ThermalStatus::Light);
        assert!(recovery.message.contains("SEVERE -> LIGHT"));
        assert_eq!(monitor.current_status(), ThermalStatus::Light);

        // Re-entering MODERATE after recovery alerts immediately once more.
        let re_escalate = monitor
            .record_android_status_at(ThermalStatus::Moderate, t0 + Duration::from_secs(31))
            .expect("re-entering MODERATE after recovery should alert");
        assert_eq!(re_escalate.level, LogSeverity::Warning);
        assert_eq!(re_escalate.status, ThermalStatus::Moderate);
        assert!(re_escalate.message.contains("LIGHT -> MODERATE"));
    }

    #[test]
    fn android_thermal_bridge_queues_bounds_and_tracks_listener_state() {
        let mut bridge = AndroidThermalBridge::default();
        assert!(!bridge.is_listener_registered());
        assert_eq!(bridge.latest_status(), None);

        bridge.set_listener_registered(true);
        assert!(bridge.is_listener_registered());

        bridge.push_status(ThermalStatus::Light);
        bridge.push_status(ThermalStatus::Moderate);
        assert_eq!(bridge.latest_status(), Some(ThermalStatus::Moderate));
        assert_eq!(
            bridge.drain_pending(),
            vec![ThermalStatus::Light, ThermalStatus::Moderate]
        );
        assert!(bridge.drain_pending().is_empty());

        for _ in 0..(MAX_PENDING_ANDROID_THERMAL_EVENTS + 5) {
            bridge.push_status(ThermalStatus::Light);
        }
        bridge.push_status(ThermalStatus::Severe);
        let drained = bridge.drain_pending();
        assert_eq!(drained.len(), MAX_PENDING_ANDROID_THERMAL_EVENTS);
        assert_eq!(drained.last(), Some(&ThermalStatus::Severe));

        bridge.push_status(ThermalStatus::None);
        bridge.discard_pending();
        assert!(bridge.drain_pending().is_empty());
        assert_eq!(bridge.latest_status(), Some(ThermalStatus::None));

        bridge.set_listener_registered(false);
        assert!(!bridge.is_listener_registered());
    }

    #[test]
    fn openxr_perf_settings_escalate_recover_with_hysteresis_and_reset() {
        let mut monitor = ThermalMonitor::with_recovery_hysteresis(Duration::from_secs(15));
        let t0 = Instant::now();

        assert_eq!(
            monitor.record_openxr_perf_settings_at(
                "CPU",
                "THERMAL",
                ThermalStatus::None,
                ThermalStatus::None,
                t0,
            ),
            None
        );

        let cpu_warn = monitor
            .record_openxr_perf_settings_at(
                "CPU",
                "THERMAL",
                ThermalStatus::None,
                ThermalStatus::Moderate,
                t0 + Duration::from_secs(1),
            )
            .expect("CPU WARNING should alert");
        assert_eq!(cpu_warn.level, LogSeverity::Warning);
        assert_eq!(cpu_warn.status, ThermalStatus::Moderate);
        assert!(cpu_warn.message.contains("CPU/THERMAL"));

        // Duplicate WARNING on CPU/THERMAL is deduplicated.
        assert_eq!(
            monitor.record_openxr_perf_settings_at(
                "CPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::Moderate,
                t0 + Duration::from_secs(2),
            ),
            None
        );

        // Rapid recovery on CPU/THERMAL within hysteresis window is suppressed.
        assert_eq!(
            monitor.record_openxr_perf_settings_at(
                "CPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::None,
                t0 + Duration::from_secs(5),
            ),
            None
        );
        assert_eq!(monitor.current_status(), ThermalStatus::Moderate);

        // GPU/THERMAL tracks independently and raises effective status to SEVERE.
        let gpu_impair = monitor
            .record_openxr_perf_settings_at(
                "GPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::Severe,
                t0 + Duration::from_secs(6),
            )
            .expect("GPU IMPAIR should alert");
        assert_eq!(gpu_impair.level, LogSeverity::Error);
        assert_eq!(gpu_impair.status, ThermalStatus::Severe);
        assert!(gpu_impair.message.contains("GPU/THERMAL"));

        // CPU/THERMAL recovers after its hysteresis window, while GPU/THERMAL remains SEVERE.
        let cpu_recover = monitor
            .record_openxr_perf_settings_at(
                "CPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::None,
                t0 + Duration::from_secs(17),
            )
            .expect("CPU recovery after hysteresis should emit");
        assert_eq!(cpu_recover.level, LogSeverity::Info);
        assert_eq!(cpu_recover.status, ThermalStatus::Severe);
        assert!(cpu_recover.message.contains("CPU/THERMAL"));

        // GPU/THERMAL recovers after its hysteresis window; effective status returns to NONE.
        let gpu_recover = monitor
            .record_openxr_perf_settings_at(
                "GPU",
                "THERMAL",
                ThermalStatus::Severe,
                ThermalStatus::None,
                t0 + Duration::from_secs(22),
            )
            .expect("GPU recovery after hysteresis should emit");
        assert_eq!(gpu_recover.level, LogSeverity::Info);
        assert_eq!(gpu_recover.status, ThermalStatus::None);
        assert_eq!(monitor.current_status(), ThermalStatus::None);

        // Reset clears previous session state.
        monitor.reset();
        assert!(
            monitor
                .record_openxr_perf_settings_at(
                    "CPU",
                    "THERMAL",
                    ThermalStatus::None,
                    ThermalStatus::Moderate,
                    t0 + Duration::from_secs(23),
                )
                .is_some()
        );
    }
}

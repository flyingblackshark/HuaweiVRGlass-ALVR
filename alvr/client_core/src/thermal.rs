use crate::logging_backend::LOG_CHANNEL_SENDER;
use alvr_common::{LogSeverity, debug, error, info, parking_lot::Mutex, warn};
use alvr_packets::ClientControlPacket;
use alvr_sockets::StreamSender;
use alvr_system_info::ThermalStatus;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThermalAlert {
    pub level: LogSeverity,
    pub message: String,
}

#[derive(Default)]
pub struct ThermalMonitor {
    last_android_status: Option<ThermalStatus>,
    last_openxr_levels: HashMap<(String, String), ThermalStatus>,
}

impl ThermalMonitor {
    pub fn reset(&mut self) {
        self.last_android_status = None;
        self.last_openxr_levels.clear();
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn record_android_status(&mut self, status: ThermalStatus) -> Option<ThermalAlert> {
        if self.last_android_status == Some(status) {
            return None;
        }

        let previous = self.last_android_status.replace(status);
        if !status.is_elevated() {
            return None;
        }

        let previous_label = previous
            .map(|level| level.to_string())
            .unwrap_or_else(|| "UNKNOWN".to_owned());

        Some(ThermalAlert {
            level: severity_for_status(status),
            message: format!(
                "[Thermal] Android thermal status transition: {previous_label} -> {status}"
            ),
        })
    }

    pub fn record_openxr_perf_settings(
        &mut self,
        domain: &str,
        sub_domain: &str,
        from_level: ThermalStatus,
        to_level: ThermalStatus,
    ) -> Option<ThermalAlert> {
        let key = (domain.to_owned(), sub_domain.to_owned());
        if self.last_openxr_levels.get(&key) == Some(&to_level) {
            return None;
        }

        self.last_openxr_levels.insert(key, to_level);
        if !to_level.is_elevated() {
            return None;
        }

        Some(ThermalAlert {
            level: severity_for_status(to_level),
            message: format!(
                "[Thermal] OpenXR PerfSettingsEXT ({domain}/{sub_domain}): {from_level} -> {to_level}"
            ),
        })
    }
}

fn severity_for_status(status: ThermalStatus) -> LogSeverity {
    if status >= ThermalStatus::Severe {
        LogSeverity::Error
    } else {
        LogSeverity::Warning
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
    if !already_mirrored
        && let Some(sender) = &mut *control_sender.lock()
    {
        sender
            .send_header(&ClientControlPacket::Log {
                level: alert.level,
                message: alert.message,
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_thermal_below_moderate_is_silent() {
        let mut monitor = ThermalMonitor::default();
        assert_eq!(monitor.record_android_status(ThermalStatus::None), None);
        assert_eq!(monitor.record_android_status(ThermalStatus::Light), None);
        assert_eq!(monitor.record_android_status(ThermalStatus::Light), None);
    }

    #[test]
    fn android_thermal_transitions_deduplicate_and_escalate() {
        let mut monitor = ThermalMonitor::default();
        assert_eq!(monitor.record_android_status(ThermalStatus::Light), None);

        let alert = monitor
            .record_android_status(ThermalStatus::Moderate)
            .expect("MODERATE transition should alert");
        assert_eq!(alert.level, LogSeverity::Warning);
        assert!(alert.message.contains("LIGHT -> MODERATE"));

        // Repeated MODERATE is deduplicated.
        assert_eq!(monitor.record_android_status(ThermalStatus::Moderate), None);

        // Escalation to SEVERE emits an Error alert.
        let alert = monitor
            .record_android_status(ThermalStatus::Severe)
            .expect("SEVERE transition should alert");
        assert_eq!(alert.level, LogSeverity::Error);
        assert!(alert.message.contains("MODERATE -> SEVERE"));

        // Recovery below MODERATE is silent, and rising again alerts once more.
        assert_eq!(monitor.record_android_status(ThermalStatus::Light), None);
        let alert = monitor
            .record_android_status(ThermalStatus::Moderate)
            .expect("re-entering MODERATE after recovery should alert");
        assert_eq!(alert.level, LogSeverity::Warning);
        assert!(alert.message.contains("LIGHT -> MODERATE"));
    }

    #[test]
    fn openxr_perf_settings_deduplicate_per_domain_and_reset() {
        let mut monitor = ThermalMonitor::default();

        assert_eq!(
            monitor.record_openxr_perf_settings(
                "CPU",
                "THERMAL",
                ThermalStatus::None,
                ThermalStatus::None,
            ),
            None
        );

        let cpu_warn = monitor
            .record_openxr_perf_settings(
                "CPU",
                "THERMAL",
                ThermalStatus::None,
                ThermalStatus::Moderate,
            )
            .expect("CPU WARNING should alert");
        assert_eq!(cpu_warn.level, LogSeverity::Warning);
        assert!(cpu_warn.message.contains("CPU/THERMAL"));

        // Duplicate WARNING on CPU/THERMAL is deduplicated.
        assert_eq!(
            monitor.record_openxr_perf_settings(
                "CPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::Moderate,
            ),
            None
        );

        // GPU/THERMAL tracks independently.
        let gpu_impair = monitor
            .record_openxr_perf_settings(
                "GPU",
                "THERMAL",
                ThermalStatus::Moderate,
                ThermalStatus::Severe,
            )
            .expect("GPU IMPAIR should alert");
        assert_eq!(gpu_impair.level, LogSeverity::Error);
        assert!(gpu_impair.message.contains("GPU/THERMAL"));

        // Reset clears previous session state.
        monitor.reset();
        assert!(
            monitor
                .record_openxr_perf_settings(
                    "CPU",
                    "THERMAL",
                    ThermalStatus::None,
                    ThermalStatus::Moderate,
                )
                .is_some()
        );
    }
}

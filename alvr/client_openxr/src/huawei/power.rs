use alvr_session::PerformanceLevel;
use alvr_system_info::ThermalStatus;

#[derive(Default, PartialEq)]
pub struct PowerHintUpdate {
    pub cpu: Option<PerformanceLevel>,
    pub gpu: Option<PerformanceLevel>,
}

/// Manages OpenXR CPU/GPU performance level hints for Huawei VR Glass sessions.
///
/// Requests `PowerSavings` while idle in the lobby or after streaming stops, applies
/// `RealTimeConfig` levels while streaming, and steps down hints under thermal stress.
#[derive(Default)]
pub struct HuaweiPowerHintController {
    streaming: bool,
    configured_cpu: Option<PerformanceLevel>,
    configured_gpu: Option<PerformanceLevel>,
    thermal_status: ThermalStatus,
    applied_cpu: Option<PerformanceLevel>,
    applied_gpu: Option<PerformanceLevel>,
}

impl HuaweiPowerHintController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_streaming(&mut self, streaming: bool) -> PowerHintUpdate {
        self.streaming = streaming;
        if !streaming {
            self.configured_cpu = None;
            self.configured_gpu = None;
        }
        self.sync_update()
    }

    pub fn set_real_time_config(
        &mut self,
        cpu: Option<PerformanceLevel>,
        gpu: Option<PerformanceLevel>,
    ) -> PowerHintUpdate {
        self.configured_cpu = cpu;
        self.configured_gpu = gpu;
        self.sync_update()
    }

    pub fn set_thermal_status(&mut self, status: ThermalStatus) -> PowerHintUpdate {
        self.thermal_status = status;
        self.sync_update()
    }

    pub fn desired_levels(&self) -> (PerformanceLevel, PerformanceLevel) {
        if !self.streaming {
            return (
                PerformanceLevel::PowerSavings,
                PerformanceLevel::PowerSavings,
            );
        }

        let base_cpu = self
            .configured_cpu
            .clone()
            .unwrap_or(PerformanceLevel::SustainedHigh);
        let base_gpu = self
            .configured_gpu
            .clone()
            .unwrap_or(PerformanceLevel::SustainedHigh);

        match self.thermal_status {
            ThermalStatus::None | ThermalStatus::Light => (base_cpu, base_gpu),
            ThermalStatus::Moderate => (
                cap_level(base_cpu, PerformanceLevel::SustainedLow),
                cap_level(base_gpu, PerformanceLevel::SustainedLow),
            ),
            ThermalStatus::Severe
            | ThermalStatus::Critical
            | ThermalStatus::Emergency
            | ThermalStatus::Shutdown => (
                PerformanceLevel::PowerSavings,
                PerformanceLevel::PowerSavings,
            ),
        }
    }

    fn sync_update(&mut self) -> PowerHintUpdate {
        let (target_cpu, target_gpu) = self.desired_levels();

        let cpu = if self.applied_cpu.as_ref() != Some(&target_cpu) {
            self.applied_cpu = Some(target_cpu.clone());
            Some(target_cpu)
        } else {
            None
        };

        let gpu = if self.applied_gpu.as_ref() != Some(&target_gpu) {
            self.applied_gpu = Some(target_gpu.clone());
            Some(target_gpu)
        } else {
            None
        };

        PowerHintUpdate { cpu, gpu }
    }
}

fn level_rank(level: &PerformanceLevel) -> u8 {
    match level {
        PerformanceLevel::PowerSavings => 0,
        PerformanceLevel::SustainedLow => 1,
        PerformanceLevel::SustainedHigh => 2,
        PerformanceLevel::Boost => 3,
    }
}

fn cap_level(level: PerformanceLevel, cap: PerformanceLevel) -> PerformanceLevel {
    if level_rank(&level) > level_rank(&cap) {
        cap
    } else {
        level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_and_streaming_stopped_request_power_savings() {
        let mut controller = HuaweiPowerHintController::new();

        let lobby = controller.set_streaming(false);
        assert!(lobby.cpu == Some(PerformanceLevel::PowerSavings));
        assert!(lobby.gpu == Some(PerformanceLevel::PowerSavings));

        // Repeated lobby update is deduplicated.
        let repeat = controller.set_streaming(false);
        assert!(repeat.cpu.is_none());
        assert!(repeat.gpu.is_none());

        // Streaming starts and RealTimeConfig sets explicit CPU/GPU levels.
        let _ = controller.set_streaming(true);
        let rt = controller.set_real_time_config(
            Some(PerformanceLevel::Boost),
            Some(PerformanceLevel::SustainedLow),
        );
        assert!(rt.cpu == Some(PerformanceLevel::Boost));
        assert!(rt.gpu == Some(PerformanceLevel::SustainedLow));

        // StreamingStopped resets both domains to PowerSavings.
        let stopped = controller.set_streaming(false);
        assert!(stopped.cpu == Some(PerformanceLevel::PowerSavings));
        assert!(stopped.gpu == Some(PerformanceLevel::PowerSavings));
    }

    #[test]
    fn thermal_stress_steps_down_and_recovers_power_hints() {
        let mut controller = HuaweiPowerHintController::new();
        let _ = controller.set_streaming(true);
        let _ = controller.set_real_time_config(
            Some(PerformanceLevel::Boost),
            Some(PerformanceLevel::SustainedHigh),
        );

        // Moderate caps both domains to SustainedLow.
        let moderate = controller.set_thermal_status(ThermalStatus::Moderate);
        assert!(moderate.cpu == Some(PerformanceLevel::SustainedLow));
        assert!(moderate.gpu == Some(PerformanceLevel::SustainedLow));

        // Severe drops both domains to PowerSavings.
        let severe = controller.set_thermal_status(ThermalStatus::Severe);
        assert!(severe.cpu == Some(PerformanceLevel::PowerSavings));
        assert!(severe.gpu == Some(PerformanceLevel::PowerSavings));

        // Recovery to Light restores configured RealTimeConfig levels.
        let recovered = controller.set_thermal_status(ThermalStatus::Light);
        assert!(recovered.cpu == Some(PerformanceLevel::Boost));
        assert!(recovered.gpu == Some(PerformanceLevel::SustainedHigh));
    }

    #[test]
    fn moderate_does_not_raise_power_savings_config() {
        let mut controller = HuaweiPowerHintController::new();
        let _ = controller.set_streaming(true);
        let _ = controller.set_real_time_config(
            Some(PerformanceLevel::PowerSavings),
            Some(PerformanceLevel::SustainedHigh),
        );

        let moderate = controller.set_thermal_status(ThermalStatus::Moderate);
        assert!(moderate.cpu.is_none());
        assert!(moderate.gpu == Some(PerformanceLevel::SustainedLow));
    }
}

use alvr_common::SlidingWindowAverage;
use alvr_events::BitrateDirectives;
use alvr_session::{
    BitrateAdaptiveFramerateConfig, BitrateConfig, BitrateMode, settings_schema::Switch,
};
use alvr_system_info::ThermalStatus;
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    time::{Duration, Instant},
};

const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
const THERMAL_MIN_BITRATE_BPS: f32 = 4_000_000.0;
const THERMAL_RECOVERY_COOLDOWN: Duration = Duration::from_secs(5);
const THERMAL_RECOVERY_STEP: f32 = 0.05;

fn thermal_scale_for_status(status: ThermalStatus) -> f32 {
    match status {
        ThermalStatus::None | ThermalStatus::Light => 1.0,
        ThermalStatus::Moderate => 0.75,
        ThermalStatus::Severe => 0.55,
        ThermalStatus::Critical | ThermalStatus::Emergency | ThermalStatus::Shutdown => 0.35,
    }
}

pub struct DynamicEncoderParams {
    pub bitrate_bps: f32,
    pub framerate: f32,
}

pub struct BitrateManager {
    nominal_frame_interval: Duration,
    frame_interval_average: SlidingWindowAverage<Duration>,
    // note: why packet_sizes_bits_history is a queue and not a sliding average? Because some
    // network samples will be dropped but not any packet size sample
    packet_bytes_history: VecDeque<(Duration, usize)>,
    packet_bytes_average: SlidingWindowAverage<f32>,
    network_latency_average: SlidingWindowAverage<Duration>,
    encoder_latency_average: SlidingWindowAverage<Duration>,
    decoder_latency_overstep_count: usize,
    last_frame_instant: Instant,
    last_update_instant: Instant,
    dynamic_decoder_max_bytes_per_frame: f32,
    thermal_status: ThermalStatus,
    thermal_bitrate_scale: f32,
    thermal_recovery_not_before: Option<Instant>,
    previous_config: Option<BitrateConfig>,
    update_needed: bool,
}

impl BitrateManager {
    pub fn new(max_history_size: usize, initial_framerate: f32) -> Self {
        Self {
            nominal_frame_interval: Duration::from_secs_f32(1. / initial_framerate),
            frame_interval_average: SlidingWindowAverage::new(
                Duration::from_millis(16),
                max_history_size,
            ),
            packet_bytes_history: VecDeque::new(),
            packet_bytes_average: SlidingWindowAverage::new(50000.0, max_history_size),
            network_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                max_history_size,
            ),
            encoder_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                max_history_size,
            ),
            decoder_latency_overstep_count: 0,
            last_frame_instant: Instant::now(),
            last_update_instant: Instant::now(),
            dynamic_decoder_max_bytes_per_frame: f32::MAX,
            thermal_status: ThermalStatus::None,
            thermal_bitrate_scale: 1.0,
            thermal_recovery_not_before: None,
            previous_config: None,
            update_needed: true,
        }
    }

    pub fn report_thermal_status(&mut self, status: ThermalStatus) {
        self.report_thermal_status_at(status, Instant::now());
    }

    fn report_thermal_status_at(&mut self, status: ThermalStatus, now: Instant) {
        self.thermal_status = status;
        let target_scale = thermal_scale_for_status(status);
        if target_scale < self.thermal_bitrate_scale {
            self.thermal_bitrate_scale = target_scale;
            self.thermal_recovery_not_before = Some(now + THERMAL_RECOVERY_COOLDOWN);
            self.update_needed = true;
        }
    }

    // Note: This is used to calculate the framerate/frame interval. The frame present is the most
    // accurate event for this use.
    pub fn report_frame_present(&mut self, config: &Switch<BitrateAdaptiveFramerateConfig>) {
        let now = Instant::now();

        let interval = now - self.last_frame_instant;
        self.last_frame_instant = now;

        if let Some(config) = config.as_option() {
            let interval_ratio =
                interval.as_secs_f32() / self.frame_interval_average.get_average().as_secs_f32();

            self.frame_interval_average.submit_sample(interval);

            if interval_ratio > config.framerate_reset_threshold_multiplier
                || interval_ratio < 1.0 / config.framerate_reset_threshold_multiplier
            {
                // Clear most of the samples, keep some for stability
                self.frame_interval_average
                    .retain(NonZeroUsize::new(5).unwrap());
                self.update_needed = true;
            }
        }
    }

    pub fn report_frame_encoded(
        &mut self,
        timestamp: Duration,
        encoder_latency: Duration,
        size_bytes: usize,
    ) {
        self.encoder_latency_average.submit_sample(encoder_latency);

        self.packet_bytes_history.push_back((timestamp, size_bytes));
    }

    #[cfg(test)]
    pub(crate) fn packet_bytes_history_len(&self) -> usize {
        self.packet_bytes_history.len()
    }

    // decoder_latency is used to learn a suitable maximum bitrate bound to avoid decoder runaway
    // latency
    pub fn report_frame_latencies(
        &mut self,
        config: &BitrateMode,
        timestamp: Duration,
        network_latency: Duration,
        decoder_latency: Duration,
    ) {
        if network_latency.is_zero() {
            return;
        }

        while let Some(&(history_timestamp, size_bytes)) = self.packet_bytes_history.front() {
            if history_timestamp == timestamp {
                self.packet_bytes_average.submit_sample(size_bytes as f32);
                self.network_latency_average.submit_sample(network_latency);

                self.packet_bytes_history.pop_front();

                break;
            } else {
                self.packet_bytes_history.pop_front();
            }
        }

        if let BitrateMode::Adaptive {
            decoder_latency_limiter: Switch::Enabled(config),
            ..
        } = &config
        {
            if decoder_latency > Duration::from_millis(config.max_decoder_latency_ms) {
                self.decoder_latency_overstep_count += 1;

                if self.decoder_latency_overstep_count == config.latency_overstep_frames {
                    self.dynamic_decoder_max_bytes_per_frame = f32::min(
                        self.packet_bytes_average.get_average(),
                        self.dynamic_decoder_max_bytes_per_frame,
                    ) * config
                        .latency_overstep_multiplier;

                    self.update_needed = true;

                    self.decoder_latency_overstep_count = 0;
                }
            } else {
                self.decoder_latency_overstep_count = 0;
            }
        }
    }

    pub fn get_encoder_params(
        &mut self,
        config: &BitrateConfig,
    ) -> Option<(DynamicEncoderParams, BitrateDirectives)> {
        self.get_encoder_params_at(config, Instant::now())
    }

    fn get_encoder_params_at(
        &mut self,
        config: &BitrateConfig,
        now: Instant,
    ) -> Option<(DynamicEncoderParams, BitrateDirectives)> {
        let target_thermal_scale = thermal_scale_for_status(self.thermal_status);
        let thermal_recovery_ready = self.thermal_bitrate_scale < target_thermal_scale
            && self
                .thermal_recovery_not_before
                .is_none_or(|not_before| now >= not_before);

        if self.previous_config.as_ref() != Some(config) {
            self.previous_config = Some(config.clone());
            // Continue method. Always update bitrate in this case
        } else if !self.update_needed
            && (now < self.last_update_instant + UPDATE_INTERVAL
                || (matches!(config.mode, BitrateMode::ConstantMbps(_)) && !thermal_recovery_ready))
        {
            return None;
        }

        if thermal_recovery_ready {
            self.thermal_bitrate_scale = f32::min(
                self.thermal_bitrate_scale + THERMAL_RECOVERY_STEP,
                target_thermal_scale,
            );
        }

        self.last_update_instant = now;
        self.update_needed = false;

        let frame_interval = if config.adapt_to_framerate.enabled() {
            self.frame_interval_average.get_average()
        } else {
            self.nominal_frame_interval
        };

        let mut bitrate_directives = BitrateDirectives::default();

        let base_bitrate_bps = match &config.mode {
            BitrateMode::ConstantMbps(bitrate_mbps) => *bitrate_mbps as f32 * 1e6,
            BitrateMode::Adaptive {
                saturation_multiplier,
                max_throughput_mbps,
                min_throughput_mbps,
                max_network_latency_ms,
                encoder_latency_limiter,
                decoder_latency_limiter,
            } => {
                let packet_bytes_average = self.packet_bytes_average.get_average();
                let network_latency_average_s =
                    self.network_latency_average.get_average().as_secs_f32();

                let mut throughput_bps =
                    packet_bytes_average * 8.0 * saturation_multiplier / network_latency_average_s;
                bitrate_directives.scaled_calculated_throughput_bps = Some(throughput_bps);

                if decoder_latency_limiter.enabled()
                    && self.dynamic_decoder_max_bytes_per_frame.is_finite()
                    && self.dynamic_decoder_max_bytes_per_frame < f32::MAX
                {
                    let frame_interval_s = frame_interval.as_secs_f32();
                    if frame_interval_s > 0.0 {
                        let max_bps =
                            self.dynamic_decoder_max_bytes_per_frame * 8.0 / frame_interval_s;
                        throughput_bps = f32::min(throughput_bps, max_bps);
                        bitrate_directives.decoder_latency_limiter_bps = Some(max_bps);
                    }
                }

                if let Switch::Enabled(max_ms) = max_network_latency_ms {
                    let max_bps =
                        throughput_bps * (*max_ms as f32 / 1000.0) / network_latency_average_s;
                    throughput_bps = f32::min(throughput_bps, max_bps);

                    bitrate_directives.network_latency_limiter_bps = Some(max_bps);
                }

                if let Switch::Enabled(config) = encoder_latency_limiter {
                    // Note: this assumes linear relationship between bitrate and encoder latency
                    // but this may not be the case
                    let saturation = self.encoder_latency_average.get_average().as_secs_f32()
                        / self.nominal_frame_interval.as_secs_f32();
                    let max_bps = throughput_bps * config.max_saturation_multiplier / saturation;
                    bitrate_directives.encoder_latency_limiter_bps = Some(max_bps);

                    if saturation > config.max_saturation_multiplier {
                        throughput_bps = f32::min(throughput_bps, max_bps);
                    }
                }

                if let Switch::Enabled(max) = max_throughput_mbps {
                    let max_bps = *max as f32 * 1e6;
                    throughput_bps = f32::min(throughput_bps, max_bps);

                    bitrate_directives.manual_max_throughput_bps = Some(max_bps);
                }
                if let Switch::Enabled(min) = min_throughput_mbps {
                    let min_bps = *min as f32 * 1e6;
                    throughput_bps = f32::max(throughput_bps, min_bps);

                    bitrate_directives.manual_min_throughput_bps = Some(min_bps);
                }

                // NB: Here we assign the calculated throughput to the requested bitrate. This is
                // crucial for the working of the adaptive bitrate algorithm. The goal is to
                // optimally occupy the available bandwidth, which is when the bitrate corresponds
                // to the throughput.
                throughput_bps
            }
        };

        let bitrate_bps = if self.thermal_bitrate_scale < 1.0 {
            let floor_bps = f32::min(base_bitrate_bps, THERMAL_MIN_BITRATE_BPS);
            f32::max(base_bitrate_bps * self.thermal_bitrate_scale, floor_bps)
        } else {
            base_bitrate_bps
        };

        bitrate_directives.requested_bitrate_bps = bitrate_bps;

        Some((
            DynamicEncoderParams {
                bitrate_bps,
                framerate: 1.0 / f32::min(frame_interval.as_secs_f32(), 1.0),
            },
            bitrate_directives,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_session::DecoderLatencyLimiter;

    fn constant_config(mbps: u64) -> BitrateConfig {
        BitrateConfig {
            mode: BitrateMode::ConstantMbps(mbps),
            adapt_to_framerate: Switch::Disabled,
            history_size: 256,
            image_corruption_fix: false,
        }
    }

    fn adaptive_config(
        decoder_limiter: Switch<DecoderLatencyLimiter>,
        max_mbps: Switch<u64>,
        min_mbps: Switch<u64>,
    ) -> BitrateConfig {
        BitrateConfig {
            mode: BitrateMode::Adaptive {
                saturation_multiplier: 1.0,
                max_throughput_mbps: max_mbps,
                min_throughput_mbps: min_mbps,
                max_network_latency_ms: Switch::Disabled,
                encoder_latency_limiter: Switch::Disabled,
                decoder_latency_limiter: decoder_limiter,
            },
            adapt_to_framerate: Switch::Disabled,
            history_size: 256,
            image_corruption_fix: false,
        }
    }

    #[test]
    fn decoder_latency_limiter_uninitialized_does_not_cap_or_skew_telemetry() {
        let mut manager = BitrateManager::new(100, 72.0);
        let config = adaptive_config(
            Switch::Enabled(DecoderLatencyLimiter {
                max_decoder_latency_ms: 15,
                latency_overstep_frames: 2,
                latency_overstep_multiplier: 0.9,
            }),
            Switch::Disabled,
            Switch::Disabled,
        );

        let (params, directives) = manager.get_encoder_params(&config).unwrap();

        assert!(directives.decoder_latency_limiter_bps.is_none());
        assert!(
            (params.bitrate_bps - 80_000_000.0).abs() < 1.0,
            "expected uncapped 80 Mbps, got {}",
            params.bitrate_bps
        );
    }

    #[test]
    fn decoder_latency_limiter_clamps_in_bits_per_second() {
        let fps = 72.0_f32;
        let mut manager = BitrateManager::new(16, fps);
        let config = adaptive_config(
            Switch::Enabled(DecoderLatencyLimiter {
                max_decoder_latency_ms: 10,
                latency_overstep_frames: 2,
                latency_overstep_multiplier: 0.8,
            }),
            Switch::Disabled,
            Switch::Disabled,
        );

        let t0 = Instant::now();
        for i in 0..2 {
            let ts = Duration::from_millis(i * 14);
            manager.report_frame_encoded(ts, Duration::from_millis(3), 50_000);
            manager.report_frame_latencies(
                &config.mode,
                ts,
                Duration::from_millis(5),
                Duration::from_millis(15),
            );
        }

        let (params, directives) = manager
            .get_encoder_params_at(&config, t0)
            .expect("expected encoder params after decoder overstep");

        let expected_limit_bps = 50_000.0 * 0.8 * 8.0 * fps;
        assert!(
            (params.bitrate_bps - expected_limit_bps).abs() < 100.0,
            "expected ~{expected_limit_bps} bps, got {}",
            params.bitrate_bps
        );
        assert!(
            (directives.decoder_latency_limiter_bps.unwrap() - expected_limit_bps).abs() < 100.0,
            "expected directive ~{expected_limit_bps} bps, got {:?}",
            directives.decoder_latency_limiter_bps
        );
    }

    #[test]
    fn thermal_cap_scales_and_recovers_in_constant_mbps_14_mode() {
        let mut manager = BitrateManager::new(16, 72.0);
        let config = constant_config(14);
        let t0 = Instant::now();

        let (initial, _) = manager
            .get_encoder_params_at(&config, t0)
            .expect("initial update should return params");
        assert_eq!(initial.bitrate_bps, 14_000_000.0);

        // Escalation to Moderate drops bitrate immediately within one update cycle.
        manager.report_thermal_status_at(ThermalStatus::Moderate, t0 + Duration::from_millis(100));
        let (moderate, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_millis(200))
            .expect("Moderate transition should trigger immediate ConstantMbps update");
        assert!((moderate.bitrate_bps - 10_500_000.0).abs() < 1.0);

        // Escalation to Severe drops bitrate further.
        manager.report_thermal_status_at(ThermalStatus::Severe, t0 + Duration::from_secs(1));
        let (severe, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(1))
            .expect("Severe transition should trigger immediate ConstantMbps update");
        assert!((severe.bitrate_bps - 7_700_000.0).abs() < 1.0);

        // Escalation to Critical drops bitrate further while respecting floor.
        manager.report_thermal_status_at(ThermalStatus::Critical, t0 + Duration::from_secs(2));
        let (critical, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(2))
            .expect("Critical transition should trigger immediate ConstantMbps update");
        assert!((critical.bitrate_bps - 4_900_000.0).abs() < 1.0);

        // Recovery to None does not jump immediately during cooldown (5s from t=2s -> t=7s).
        manager.report_thermal_status_at(ThermalStatus::None, t0 + Duration::from_secs(3));
        assert!(
            manager
                .get_encoder_params_at(&config, t0 + Duration::from_secs(5))
                .is_none(),
            "ConstantMbps should remain at throttled bitrate during recovery cooldown"
        );

        // After cooldown, bitrate steps up gradually on each UPDATE_INTERVAL back to 14 Mbps.
        let mut last_bps = critical.bitrate_bps;
        let mut now = t0 + Duration::from_secs(7);
        for _ in 0..20 {
            if let Some((params, _)) = manager.get_encoder_params_at(&config, now) {
                assert!(params.bitrate_bps > last_bps);
                last_bps = params.bitrate_bps;
            }
            now += UPDATE_INTERVAL;
        }
        assert!(
            (last_bps - 14_000_000.0).abs() < 1.0,
            "expected full recovery to 14 Mbps, got {last_bps}"
        );
    }

    #[test]
    fn thermal_cap_scales_and_recovers_in_adaptive_mode_with_floor() {
        let mut manager = BitrateManager::new(16, 72.0);
        let config = adaptive_config(Switch::Disabled, Switch::Enabled(20), Switch::Enabled(8));
        let t0 = Instant::now();

        let (initial, _) = manager
            .get_encoder_params_at(&config, t0)
            .expect("initial adaptive update");
        assert_eq!(initial.bitrate_bps, 20_000_000.0);

        // Moderate scales 20 Mbps -> 15 Mbps.
        manager.report_thermal_status_at(ThermalStatus::Moderate, t0 + Duration::from_secs(1));
        let (moderate, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(1))
            .expect("Moderate adaptive update");
        assert!((moderate.bitrate_bps - 15_000_000.0).abs() < 1.0);

        // Critical scales 20 Mbps -> 7 Mbps.
        manager.report_thermal_status_at(ThermalStatus::Critical, t0 + Duration::from_secs(2));
        let (critical, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(2))
            .expect("Critical adaptive update");
        assert!((critical.bitrate_bps - 7_000_000.0).abs() < 1.0);

        // Recovery steps up after cooldown.
        manager.report_thermal_status_at(ThermalStatus::None, t0 + Duration::from_secs(3));
        let (during_cooldown, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(5))
            .expect("Adaptive mode still updates periodically during cooldown");
        assert!((during_cooldown.bitrate_bps - 7_000_000.0).abs() < 1.0);

        let (first_step, _) = manager
            .get_encoder_params_at(&config, t0 + Duration::from_secs(7))
            .expect("Adaptive mode should step up after cooldown");
        assert!((first_step.bitrate_bps - 8_000_000.0).abs() < 1.0);

        // Verify minimum bitrate floor (4 Mbps) on a 10 Mbps stream under Critical (0.35 * 10 = 3.5 -> 4.0).
        let low_config = constant_config(10);
        manager.report_thermal_status_at(ThermalStatus::Critical, t0 + Duration::from_secs(8));
        let (floored, _) = manager
            .get_encoder_params_at(&low_config, t0 + Duration::from_secs(8))
            .expect("Critical update on 10 Mbps config");
        assert!((floored.bitrate_bps - THERMAL_MIN_BITRATE_BPS).abs() < 1.0);
    }
}

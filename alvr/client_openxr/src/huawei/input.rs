use alvr_common::{
    LEFT_THUMBSTICK_X_ID, LEFT_THUMBSTICK_Y_ID, Pose, RIGHT_THUMBSTICK_X_ID, RIGHT_THUMBSTICK_Y_ID,
    glam::Vec3,
};
use alvr_packets::{ButtonEntry, ButtonValue};
use std::time::{Duration, Instant};

// Huawei HVRSDK 3.5.0.82 (`HxrController::updateInputs`) already maps raw [0.0, 1.0] ADC
// readings via `(raw - 0.5) * 2.0` into [-1.0, +1.0] before returning them from
// `xrGetActionStateFloat` (with Y still inverted: up = -1.0, down = +1.0). Applying a second
// `(v - 0.5) * 2.0` pins the resting thumbstick to the top-left corner (-0.707, +0.707).
// Compensate for the measured hardware resting center (~(0.485, 0.455) => xr (-0.03, -0.09))
// and apply a 14% radial deadzone remapped linearly back to [0.0, 1.0].
const HUAWEI_THUMBSTICK_CENTER_OFFSET_X: f32 = 0.03;
const HUAWEI_THUMBSTICK_CENTER_OFFSET_Y: f32 = 0.09;
const HUAWEI_THUMBSTICK_DEADZONE: f32 = 0.14;

const MIN_VELOCITY_DT_S: f32 = 1e-4;
const MAX_VELOCITY_DT_S: f32 = 0.1;
const VELOCITY_SMOOTHING_ALPHA: f32 = 0.5;
const VELOCITY_ZERO_EPSILON: f32 = 1e-4;
const MIN_QUAT_NORM_SQ: f32 = 1e-6;

pub const MAX_CONTROLLER_LINEAR_VELOCITY_MPS: f32 = 20.0;
pub const MAX_CONTROLLER_ANGULAR_VELOCITY_RAD_S: f32 = 30.0;
pub const MAX_HEAD_LINEAR_VELOCITY_MPS: f32 = 10.0;
pub const MAX_HEAD_ANGULAR_VELOCITY_RAD_S: f32 = 20.0;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const DEFAULT_HUAWEI_FRAME_INTERVAL: Duration = Duration::from_nanos(14_285_714);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_FRAME_POLL_BUDGET_FRACTION: f32 = 0.55;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_MIN_RENDER_HEADROOM: Duration = Duration::from_micros(6_400);

/// Normalizes Huawei 6DoF controller thumbstick axes returned by HVRSDK OpenXR (`[-1.0, 1.0]`,
/// inverted Y) into standard `[-1.0, 1.0]` coordinates (up positive) with center calibration
/// and a radial deadzone.
pub fn normalize_thumbstick(xr_x: f32, xr_y: f32) -> (f32, f32) {
    if !xr_x.is_finite() || !xr_y.is_finite() {
        return (0.0, 0.0);
    }

    let x = (xr_x + HUAWEI_THUMBSTICK_CENTER_OFFSET_X).clamp(-1.0, 1.0);
    let y = (-(xr_y + HUAWEI_THUMBSTICK_CENTER_OFFSET_Y)).clamp(-1.0, 1.0);
    let magnitude = (x * x + y * y).sqrt();

    if magnitude <= HUAWEI_THUMBSTICK_DEADZONE {
        return (0.0, 0.0);
    }

    let remapped_magnitude = ((magnitude - HUAWEI_THUMBSTICK_DEADZONE)
        / (1.0 - HUAWEI_THUMBSTICK_DEADZONE))
        .clamp(0.0, 1.0);
    let scale = remapped_magnitude / magnitude;

    (x * scale, y * scale)
}

/// Applies Huawei thumbstick normalization to raw scalar button updates in place.
#[allow(dead_code)]
pub fn normalize_thumbstick_entries(
    entries: &mut [ButtonEntry],
    raw_left: &mut (f32, f32),
    raw_right: &mut (f32, f32),
) {
    for entry in entries.iter() {
        if let ButtonValue::Scalar(value) = entry.value {
            if entry.path_id == *LEFT_THUMBSTICK_X_ID {
                raw_left.0 = value;
            } else if entry.path_id == *LEFT_THUMBSTICK_Y_ID {
                raw_left.1 = value;
            } else if entry.path_id == *RIGHT_THUMBSTICK_X_ID {
                raw_right.0 = value;
            } else if entry.path_id == *RIGHT_THUMBSTICK_Y_ID {
                raw_right.1 = value;
            }
        }
    }

    let (lx, ly) = normalize_thumbstick(raw_left.0, raw_left.1);
    let (rx, ry) = normalize_thumbstick(raw_right.0, raw_right.1);

    for entry in entries.iter_mut() {
        if entry.path_id == *LEFT_THUMBSTICK_X_ID {
            entry.value = ButtonValue::Scalar(lx);
        } else if entry.path_id == *LEFT_THUMBSTICK_Y_ID {
            entry.value = ButtonValue::Scalar(ly);
        } else if entry.path_id == *RIGHT_THUMBSTICK_X_ID {
            entry.value = ButtonValue::Scalar(rx);
        } else if entry.path_id == *RIGHT_THUMBSTICK_Y_ID {
            entry.value = ButtonValue::Scalar(ry);
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct HuaweiVelocityEstimator {
    last_sample: Option<(Duration, Pose)>,
    linear_velocity: Vec3,
    angular_velocity: Vec3,
}

impl HuaweiVelocityEstimator {
    pub fn reset(&mut self) {
        self.last_sample = None;
        self.linear_velocity = Vec3::ZERO;
        self.angular_velocity = Vec3::ZERO;
    }

    pub fn update(&mut self, timestamp: Duration, pose: Pose) -> (Vec3, Vec3) {
        self.update_with_limits(
            timestamp,
            pose,
            MAX_CONTROLLER_LINEAR_VELOCITY_MPS,
            MAX_CONTROLLER_ANGULAR_VELOCITY_RAD_S,
        )
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn update_head(&mut self, timestamp: Duration, pose: Pose) -> (Vec3, Vec3) {
        self.update_with_limits(
            timestamp,
            pose,
            MAX_HEAD_LINEAR_VELOCITY_MPS,
            MAX_HEAD_ANGULAR_VELOCITY_RAD_S,
        )
    }

    fn update_with_limits(
        &mut self,
        timestamp: Duration,
        pose: Pose,
        max_linear_speed: f32,
        max_angular_speed: f32,
    ) -> (Vec3, Vec3) {
        let Some(normalized_pose) = normalize_finite_pose(pose) else {
            self.reset();
            return (Vec3::ZERO, Vec3::ZERO);
        };

        let Some((prev_timestamp, prev_pose)) = self.last_sample else {
            self.last_sample = Some((timestamp, normalized_pose));
            self.linear_velocity = Vec3::ZERO;
            self.angular_velocity = Vec3::ZERO;
            return (Vec3::ZERO, Vec3::ZERO);
        };

        let Some(dt) = timestamp.checked_sub(prev_timestamp) else {
            self.last_sample = Some((timestamp, normalized_pose));
            self.linear_velocity = Vec3::ZERO;
            self.angular_velocity = Vec3::ZERO;
            return (Vec3::ZERO, Vec3::ZERO);
        };

        let dt_s = dt.as_secs_f32();
        if !dt_s.is_finite() || !(MIN_VELOCITY_DT_S..=MAX_VELOCITY_DT_S).contains(&dt_s) {
            self.last_sample = Some((timestamp, normalized_pose));
            self.linear_velocity = Vec3::ZERO;
            self.angular_velocity = Vec3::ZERO;
            return (Vec3::ZERO, Vec3::ZERO);
        }

        let raw_linear = (normalized_pose.position - prev_pose.position) / dt_s;
        let mut delta_orientation =
            (normalized_pose.orientation * prev_pose.orientation.conjugate()).normalize();
        if delta_orientation.w < 0.0 {
            delta_orientation = -delta_orientation;
        }
        let raw_angular = delta_orientation.to_scaled_axis() / dt_s;

        if !raw_linear.is_finite() || !raw_angular.is_finite() {
            self.reset();
            return (Vec3::ZERO, Vec3::ZERO);
        }

        let clamped_linear = raw_linear.clamp_length_max(max_linear_speed);
        let clamped_angular = raw_angular.clamp_length_max(max_angular_speed);

        let mut smoothed_linear = self
            .linear_velocity
            .lerp(clamped_linear, VELOCITY_SMOOTHING_ALPHA);
        let mut smoothed_angular = self
            .angular_velocity
            .lerp(clamped_angular, VELOCITY_SMOOTHING_ALPHA);

        if smoothed_linear.length_squared() < VELOCITY_ZERO_EPSILON * VELOCITY_ZERO_EPSILON {
            smoothed_linear = Vec3::ZERO;
        }
        if smoothed_angular.length_squared() < VELOCITY_ZERO_EPSILON * VELOCITY_ZERO_EPSILON {
            smoothed_angular = Vec3::ZERO;
        }

        self.last_sample = Some((timestamp, normalized_pose));
        self.linear_velocity = smoothed_linear;
        self.angular_velocity = smoothed_angular;

        (self.linear_velocity, self.angular_velocity)
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn is_valid_pose(pose: Pose) -> bool {
    normalize_finite_pose(pose).is_some()
}

fn normalize_finite_pose(pose: Pose) -> Option<Pose> {
    if !pose.position.is_finite() || !pose.orientation.is_finite() {
        return None;
    }

    let norm_sq = pose.orientation.length_squared();
    if !norm_sq.is_finite() || norm_sq <= MIN_QUAT_NORM_SQ {
        return None;
    }

    Some(Pose {
        position: pose.position,
        orientation: pose.orientation.normalize(),
    })
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn sanitize_huawei_head_velocity(
    runtime_linear: Option<Vec3>,
    runtime_angular: Option<Vec3>,
    fallback_linear: Vec3,
    fallback_angular: Vec3,
) -> (Vec3, Vec3) {
    let linear = runtime_linear
        .filter(|v| v.is_finite() && v.length() <= MAX_HEAD_LINEAR_VELOCITY_MPS)
        .unwrap_or_else(|| {
            if fallback_linear.is_finite() {
                fallback_linear.clamp_length_max(MAX_HEAD_LINEAR_VELOCITY_MPS)
            } else {
                Vec3::ZERO
            }
        });

    let angular = runtime_angular
        .filter(|v| v.is_finite() && v.length() <= MAX_HEAD_ANGULAR_VELOCITY_RAD_S)
        .unwrap_or_else(|| {
            if fallback_angular.is_finite() {
                fallback_angular.clamp_length_max(MAX_HEAD_ANGULAR_VELOCITY_RAD_S)
            } else {
                Vec3::ZERO
            }
        });

    (linear, angular)
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn estimate_render_poll_timestamp(
    runtime_now: Option<Duration>,
    vsync_time: Duration,
    frame_interval: Duration,
    last_poll_timestamp: &mut Option<Duration>,
) -> Duration {
    let candidate = if let Some(now) = runtime_now {
        now
    } else {
        let display_lead_time = if frame_interval.is_zero() {
            DEFAULT_HUAWEI_FRAME_INTERVAL
        } else {
            frame_interval
        };
        let estimated = vsync_time.saturating_sub(display_lead_time);
        if estimated.is_zero() && !vsync_time.is_zero() {
            Duration::from_nanos(1)
        } else {
            estimated
        }
    };

    let monotonic = match *last_poll_timestamp {
        Some(prev) => candidate.max(prev),
        None => candidate,
    };
    *last_poll_timestamp = Some(monotonic);
    monotonic
}

pub fn estimate_vsync_queue(frame_interval: Duration, render_elapsed: Duration) -> Duration {
    frame_interval.saturating_sub(render_elapsed)
}

/// Minimum interval between `xrApplyHapticFeedback` IPC calls per Huawei 6DoF controller.
///
/// On HVRSDK 3.5, every `apply_feedback` invokes a synchronous JNI + Binder IPC call
/// (`ThirdPartyController.startVibrate` -> `ArvrRuntimeService`) and writes a wireless RF packet
/// to the 6DoF controller. Unthrottled 100-160 Hz SteamVR haptics flood this pipeline and drop the
/// 6DoF controller link (`no this controller index(0)`). Coalescing to ~22 Hz preserves crisp
/// rumble while cutting IPC/RF traffic by >85%.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_HAPTIC_MIN_INTERVAL: Duration = Duration::from_millis(45);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_HAPTIC_ERROR_BACKOFF: Duration = Duration::from_millis(300);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_HAPTIC_MIN_AMPLITUDE: f32 = 0.02;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_HAPTIC_MIN_DURATION: Duration = Duration::from_millis(20);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const HUAWEI_HAPTIC_MAX_DURATION: Duration = Duration::from_millis(250);

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HuaweiHapticCommand {
    pub duration: Duration,
    pub frequency: f32,
    pub amplitude: f32,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Default)]
struct PerHandHapticsState {
    pending: Option<HuaweiHapticCommand>,
    next_allowed: Option<std::time::Instant>,
}

/// Coalesces and rate-limits haptic pulses independently per Huawei 6DoF controller.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Default)]
pub struct HuaweiHapticsLimiter {
    hands: [PerHandHapticsState; 2],
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl HuaweiHapticsLimiter {
    pub fn reset(&mut self) {
        self.hands = [
            PerHandHapticsState::default(),
            PerHandHapticsState::default(),
        ];
    }

    pub fn enqueue(&mut self, hand_idx: usize, duration: Duration, frequency: f32, amplitude: f32) {
        let Some(state) = self.hands.get_mut(hand_idx) else {
            return;
        };
        if !amplitude.is_finite() || duration.is_zero() {
            return;
        }

        let amplitude = amplitude.clamp(0.0, 1.0);
        if amplitude < HUAWEI_HAPTIC_MIN_AMPLITUDE {
            return;
        }

        let frequency = if frequency.is_finite() {
            frequency.max(0.0)
        } else {
            0.0
        };
        let duration = duration.clamp(HUAWEI_HAPTIC_MIN_DURATION, HUAWEI_HAPTIC_MAX_DURATION);

        match &mut state.pending {
            Some(existing) => {
                if amplitude >= existing.amplitude {
                    existing.amplitude = amplitude;
                    existing.frequency = frequency;
                }
                existing.duration = existing.duration.max(duration);
            }
            None => {
                state.pending = Some(HuaweiHapticCommand {
                    duration,
                    frequency,
                    amplitude,
                });
            }
        }
    }

    pub fn take_ready(
        &mut self,
        hand_idx: usize,
        now: std::time::Instant,
    ) -> Option<HuaweiHapticCommand> {
        let state = self.hands.get_mut(hand_idx)?;
        if state.next_allowed.is_some_and(|next| now < next) {
            return None;
        }

        let cmd = state.pending.take()?;
        state.next_allowed = Some(now + HUAWEI_HAPTIC_MIN_INTERVAL);
        Some(cmd)
    }

    pub fn report_error(&mut self, hand_idx: usize, now: std::time::Instant) {
        if let Some(state) = self.hands.get_mut(hand_idx) {
            state.pending = None;
            state.next_allowed = Some(now + HUAWEI_HAPTIC_ERROR_BACKOFF);
        }
    }
}

/// Computes the video-frame poll deadline anchored to `frame_wait_end` (`xrWaitFrame` return),
/// capping the wait budget at 55% of `frame_interval` while reserving at least 6.4 ms for
/// inline tracking, dual-eye swapchain rendering, and `xrEndFrame`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn compute_frame_poll_deadline(frame_wait_end: Instant, frame_interval: Duration) -> Instant {
    let fractional_budget = frame_interval.mul_f32(HUAWEI_FRAME_POLL_BUDGET_FRACTION);
    let headroom_capped_budget = frame_interval.saturating_sub(HUAWEI_MIN_RENDER_HEADROOM);
    frame_wait_end + fractional_budget.min(headroom_capped_budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::glam::Quat;

    fn assert_near(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.0001,
            "expected {expected}, got {actual}"
        );
    }

    fn assert_vec3_near(actual: Vec3, expected: Vec3, tol: f32) {
        assert!(
            (actual - expected).length() <= tol,
            "expected {expected:?}, got {actual:?} (tol={tol})"
        );
    }

    fn assert_thumbstick(raw: (f32, f32), expected: (f32, f32)) {
        let actual = normalize_thumbstick(raw.0, raw.1);

        assert_near(actual.0, expected.0);
        assert_near(actual.1, expected.1);
    }

    #[test]
    fn centers_huawei_range_and_inverts_y() {
        // Resting center for HVRSDK 3.5.0.82 OpenXR [-1, 1] output
        assert_thumbstick((-0.03, -0.09), (0.0, 0.0));
        assert_thumbstick((0.0, 0.0), (0.0, 0.0));
        // Cardinal full deflections
        assert_thumbstick((-1.0, -0.09), (-0.96511626, 0.0));
        assert_thumbstick((1.0, -0.09), (1.0, 0.0));
        assert_thumbstick((-0.03, -1.09), (0.0, 1.0));
        assert_thumbstick((-0.03, 0.91), (0.0, -1.0));
    }

    #[test]
    fn removes_observed_idle_drift_for_both_controllers() {
        // Real HVRSDK 3.5.0.82 OpenXR resting samples captured on Huawei 6DoF controllers
        assert_thumbstick((-0.058, -0.130), (0.0, 0.0));
        assert_thumbstick((0.026, -0.120), (0.0, 0.0));
        assert_thumbstick((-0.053, -0.143), (0.0, 0.0));
        assert_thumbstick((-0.016, -0.082), (0.0, 0.0));
        assert_thumbstick((-0.022, -0.079), (0.0, 0.0));
        // Non-finite inputs are rejected safely
        assert_thumbstick((f32::NAN, 0.0), (0.0, 0.0));
        assert_thumbstick((0.0, f32::INFINITY), (0.0, 0.0));
    }

    #[test]
    fn applies_a_radial_deadzone_and_clamps_the_outer_range() {
        let (x, y) = normalize_thumbstick(1.0, -1.0);
        let magnitude = (x * x + y * y).sqrt();

        assert_near(magnitude, 1.0);
        assert!(x > 0.65 && x < 0.78);
        assert!(y > 0.62 && y < 0.76);

        let (x, y) = normalize_thumbstick(0.47, -0.09);
        assert!(x > 0.0 && x < 0.5);
        assert_near(y, 0.0);
    }

    #[test]
    fn estimates_and_smooths_linear_velocity() {
        let mut estimator = HuaweiVelocityEstimator::default();
        let dt = Duration::from_millis(20);
        let target_vel = Vec3::new(2.0, -1.0, 0.5);

        let (lin0, ang0) = estimator.update(Duration::from_millis(100), Pose::IDENTITY);
        assert_eq!(lin0, Vec3::ZERO);
        assert_eq!(ang0, Vec3::ZERO);

        // First step after initial sample is smoothed from ZERO with alpha = 0.5
        let pose1 = Pose {
            position: target_vel * dt.as_secs_f32(),
            orientation: Quat::IDENTITY,
        };
        let (lin1, ang1) = estimator.update(Duration::from_millis(120), pose1);
        assert_vec3_near(lin1, target_vel * 0.5, 1e-3);
        assert_eq!(ang1, Vec3::ZERO);

        // Repeated constant-velocity steps converge toward the true velocity
        let mut last_lin = lin1;
        for step in 2..=12 {
            let t = Duration::from_millis(100 + step * 20);
            let pose = Pose {
                position: target_vel * (step as f32 * dt.as_secs_f32()),
                orientation: Quat::IDENTITY,
            };
            let (lin, ang) = estimator.update(t, pose);
            assert!(lin.length() > last_lin.length());
            assert_eq!(ang, Vec3::ZERO);
            last_lin = lin;
        }
        assert_vec3_near(last_lin, target_vel, 1e-2);
    }

    #[test]
    fn estimates_angular_velocity_with_shortest_arc() {
        let mut estimator = HuaweiVelocityEstimator::default();
        let dt_s = 0.02;
        let omega = 4.0_f32; // rad/s around Y

        estimator.update(Duration::from_millis(100), Pose::IDENTITY);

        let mut last_ang = Vec3::ZERO;
        for step in 1..=12 {
            let angle = omega * (step as f32 * dt_s);
            let mut q = Quat::from_rotation_y(angle);
            // Flip quaternion sign on odd steps to verify shortest-arc canonicalization
            if step % 2 == 1 {
                q = -q;
            }
            let (lin, ang) = estimator.update(
                Duration::from_millis(100 + step * 20),
                Pose {
                    position: Vec3::ZERO,
                    orientation: q,
                },
            );
            assert_eq!(lin, Vec3::ZERO);
            last_ang = ang;
        }

        assert_vec3_near(last_ang, Vec3::new(0.0, omega, 0.0), 0.02);
    }

    #[test]
    fn clamps_excessive_linear_and_angular_spikes() {
        let mut estimator = HuaweiVelocityEstimator::default();
        estimator.update(Duration::from_millis(100), Pose::IDENTITY);

        // Huge jump: 100 m in 10 ms => 10,000 m/s raw linear velocity
        let spike_pose = Pose {
            position: Vec3::new(100.0, 0.0, 0.0),
            orientation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        };
        let (lin, ang) = estimator.update(Duration::from_millis(110), spike_pose);

        assert!(lin.is_finite());
        assert!(ang.is_finite());
        assert!(lin.length() <= MAX_CONTROLLER_LINEAR_VELOCITY_MPS);
        assert!(ang.length() <= MAX_CONTROLLER_ANGULAR_VELOCITY_RAD_S);
        // Raw 10000 m/s clamped to 20 m/s, smoothed with alpha 0.5 from 0 => 10 m/s
        assert_vec3_near(lin, Vec3::new(10.0, 0.0, 0.0), 1e-3);
        // Raw ~157 rad/s clamped to 30 rad/s, smoothed with alpha 0.5 from 0 => 15 rad/s
        assert_vec3_near(ang, Vec3::new(0.0, 0.0, 15.0), 1e-2);
    }

    #[test]
    fn resets_on_tracking_loss_non_finite_pose_and_bad_dt() {
        let mut estimator = HuaweiVelocityEstimator::default();

        // Build non-zero velocity
        estimator.update(Duration::from_millis(100), Pose::IDENTITY);
        let (lin, _) = estimator.update(
            Duration::from_millis(120),
            Pose {
                position: Vec3::new(0.04, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert!(lin.length() > 0.5);

        // Zero dt resets to zero
        let (lin, ang) = estimator.update(
            Duration::from_millis(120),
            Pose {
                position: Vec3::new(0.08, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert_eq!(lin, Vec3::ZERO);
        assert_eq!(ang, Vec3::ZERO);

        // Excessive dt (> 100ms) resets to zero, then next normal frame recovers
        let (lin, ang) = estimator.update(
            Duration::from_millis(400),
            Pose {
                position: Vec3::new(1.0, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert_eq!(lin, Vec3::ZERO);
        assert_eq!(ang, Vec3::ZERO);

        let (lin, _) = estimator.update(
            Duration::from_millis(420),
            Pose {
                position: Vec3::new(1.04, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert!(lin.length() > 0.5);

        // Non-finite pose resets to zero
        let (lin, ang) = estimator.update(
            Duration::from_millis(440),
            Pose {
                position: Vec3::new(f32::NAN, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert_eq!(lin, Vec3::ZERO);
        assert_eq!(ang, Vec3::ZERO);

        // Explicit tracking-loss reset clears state
        estimator.update(Duration::from_millis(460), Pose::IDENTITY);
        let (lin, _) = estimator.update(
            Duration::from_millis(480),
            Pose {
                position: Vec3::new(0.04, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert!(lin.length() > 0.5);

        estimator.reset();
        let (lin, ang) = estimator.update(
            Duration::from_millis(500),
            Pose {
                position: Vec3::new(0.08, 0.0, 0.0),
                orientation: Quat::IDENTITY,
            },
        );
        assert_eq!(lin, Vec3::ZERO);
        assert_eq!(ang, Vec3::ZERO);
    }

    #[test]
    fn stationary_controller_outputs_zero_velocity() {
        let mut estimator = HuaweiVelocityEstimator::default();
        let stationary_pose = Pose {
            position: Vec3::new(0.2, 1.1, -0.4),
            orientation: Quat::from_rotation_x(0.3),
        };

        for step in 0..5 {
            let (lin, ang) =
                estimator.update(Duration::from_millis(100 + step * 14), stationary_pose);
            assert_eq!(lin, Vec3::ZERO);
            assert_eq!(ang, Vec3::ZERO);
        }
    }

    #[test]
    fn sanitizes_huawei_head_velocity_and_falls_back_on_corrupted_values() {
        let fallback_lin = Vec3::new(0.3, -0.1, 0.2);
        let fallback_ang = Vec3::new(0.0, 0.8, 0.0);

        // Valid finite runtime velocities are preserved
        let (lin, ang) = sanitize_huawei_head_velocity(
            Some(Vec3::new(0.5, 0.0, 0.0)),
            Some(Vec3::new(0.0, 1.2, 0.0)),
            fallback_lin,
            fallback_ang,
        );
        assert_eq!(lin, Vec3::new(0.5, 0.0, 0.0));
        assert_eq!(ang, Vec3::new(0.0, 1.2, 0.0));

        // NaN and absurdly huge runtime velocities fall back to finite-difference estimate
        let (lin, ang) = sanitize_huawei_head_velocity(
            Some(Vec3::new(f32::NAN, 0.0, 0.0)),
            Some(Vec3::new(1e6, 0.0, 0.0)),
            fallback_lin,
            fallback_ang,
        );
        assert_eq!(lin, fallback_lin);
        assert_eq!(ang, fallback_ang);

        // Missing runtime velocities fall back to finite-difference estimate
        let (lin, ang) = sanitize_huawei_head_velocity(None, None, fallback_lin, fallback_ang);
        assert_eq!(lin, fallback_lin);
        assert_eq!(ang, fallback_ang);
    }

    #[test]
    fn estimates_monotonic_render_poll_timestamp_without_future_vsync() {
        let frame_interval = Duration::from_nanos(14_285_714);
        let mut last_poll = None;

        // Without xr_runtime_now, subtracts display lead time from future vsync_time
        let vsync1 = Duration::from_millis(1000);
        let poll1 = estimate_render_poll_timestamp(None, vsync1, frame_interval, &mut last_poll);
        assert!(poll1 < vsync1);
        assert_eq!(poll1, vsync1 - frame_interval);

        // Next frame advances monotonically
        let vsync2 = vsync1 + frame_interval;
        let poll2 = estimate_render_poll_timestamp(None, vsync2, frame_interval, &mut last_poll);
        assert!(poll2 > poll1);
        assert!(poll2 < vsync2);

        // Regressing vsync never moves poll timestamp backward
        let poll3 = estimate_render_poll_timestamp(None, vsync1, frame_interval, &mut last_poll);
        assert_eq!(poll3, poll2);

        // When xr_runtime_now is available, uses it directly (still monotonic)
        let runtime_now = vsync2 + Duration::from_millis(5);
        let poll4 = estimate_render_poll_timestamp(
            Some(runtime_now),
            vsync2 + frame_interval,
            frame_interval,
            &mut last_poll,
        );
        assert_eq!(poll4, runtime_now);
    }

    #[test]
    fn estimates_vsync_queue_from_frame_interval_and_render_elapsed() {
        let frame_interval = Duration::from_millis(14);
        assert_eq!(
            estimate_vsync_queue(frame_interval, Duration::from_millis(4)),
            Duration::from_millis(10)
        );
        assert_eq!(
            estimate_vsync_queue(frame_interval, Duration::from_millis(20)),
            Duration::ZERO
        );
    }

    #[test]
    fn haptics_limiter_coalesces_bursts_and_caps_dispatch_rate_per_hand() {
        let mut limiter = HuaweiHapticsLimiter::default();
        let t0 = std::time::Instant::now();

        // Noise amplitude is dropped
        limiter.enqueue(0, Duration::from_millis(10), 0.0, 0.005);
        assert_eq!(limiter.take_ready(0, t0), None);

        // Multiple pulses in one frame coalesce to strongest amplitude and longest clamped duration
        limiter.enqueue(0, Duration::from_millis(10), 100.0, 0.2);
        limiter.enqueue(0, Duration::from_millis(60), 160.0, 0.5);
        limiter.enqueue(0, Duration::from_millis(12), 80.0, 0.1);

        let first = limiter.take_ready(0, t0).unwrap();
        assert_near(first.amplitude, 0.5);
        assert_near(first.frequency, 160.0);
        assert_eq!(first.duration, Duration::from_millis(60));

        // Right hand is independent of left hand's cooldown
        limiter.enqueue(1, Duration::from_millis(10), 0.0, 0.3);
        let right = limiter.take_ready(1, t0).unwrap();
        assert_eq!(right.duration, HUAWEI_HAPTIC_MIN_DURATION);

        // Left hand throttled during cooldown window, then fires once after 45 ms
        limiter.enqueue(0, Duration::from_millis(10), 0.0, 0.25);
        assert_eq!(limiter.take_ready(0, t0 + Duration::from_millis(20)), None);
        let second = limiter
            .take_ready(0, t0 + HUAWEI_HAPTIC_MIN_INTERVAL)
            .unwrap();
        assert_near(second.amplitude, 0.25);

        // Error applies 300 ms backoff so disconnected controllers are not hammered
        limiter.report_error(0, t0 + HUAWEI_HAPTIC_MIN_INTERVAL);
        limiter.enqueue(0, Duration::from_millis(30), 0.0, 0.6);
        assert_eq!(
            limiter.take_ready(
                0,
                t0 + HUAWEI_HAPTIC_MIN_INTERVAL + Duration::from_millis(100)
            ),
            None
        );
        assert!(
            limiter
                .take_ready(
                    0,
                    t0 + HUAWEI_HAPTIC_MIN_INTERVAL + HUAWEI_HAPTIC_ERROR_BACKOFF
                )
                .is_some()
        );
    }

    #[test]
    fn computes_frame_poll_deadline_anchored_to_frame_wait_end_at_70hz() {
        let frame_interval = DEFAULT_HUAWEI_FRAME_INTERVAL;
        let anchor_a = Instant::now();
        let shift = Duration::from_millis(3);
        let anchor_b = anchor_a + shift;

        let deadline_a = compute_frame_poll_deadline(anchor_a, frame_interval);
        let deadline_b = compute_frame_poll_deadline(anchor_b, frame_interval);

        // Anchored directly to frame_wait_end
        assert_eq!(deadline_b.duration_since(deadline_a), shift);

        // 55% of 14.285714 ms is ~7.857 ms, leaving ~6.429 ms (>= 6.4 ms) of render headroom
        let wait_budget = deadline_a.duration_since(anchor_a);
        assert_eq!(
            wait_budget,
            frame_interval.mul_f32(HUAWEI_FRAME_POLL_BUDGET_FRACTION)
        );
        let remaining_headroom = frame_interval.saturating_sub(wait_budget);
        assert!(remaining_headroom >= HUAWEI_MIN_RENDER_HEADROOM);
    }

    #[test]
    fn computes_frame_poll_deadline_without_underflow_for_zero_and_tiny_intervals() {
        let anchor = Instant::now();

        for interval in [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_millis(3),
            HUAWEI_MIN_RENDER_HEADROOM,
        ] {
            let deadline = compute_frame_poll_deadline(anchor, interval);
            assert_eq!(deadline, anchor);
        }
    }

    #[test]
    fn computes_frame_poll_deadline_enforcing_fractional_cap_and_min_headroom() {
        let anchor = Instant::now();

        // Shorter 90 Hz interval (11.111 ms): headroom floor (6.4 ms) is tighter than 55% cap
        let interval_90hz = Duration::from_nanos(11_111_111);
        let deadline_90hz = compute_frame_poll_deadline(anchor, interval_90hz);
        let wait_90hz = deadline_90hz.duration_since(anchor);
        assert_eq!(wait_90hz, interval_90hz - HUAWEI_MIN_RENDER_HEADROOM);
        assert_eq!(interval_90hz - wait_90hz, HUAWEI_MIN_RENDER_HEADROOM);

        // Longer 60 Hz interval (16.667 ms): 55% cap is tighter than 6.4 ms headroom floor
        let interval_60hz = Duration::from_nanos(16_666_667);
        let deadline_60hz = compute_frame_poll_deadline(anchor, interval_60hz);
        let wait_60hz = deadline_60hz.duration_since(anchor);
        assert_eq!(
            wait_60hz,
            interval_60hz.mul_f32(HUAWEI_FRAME_POLL_BUDGET_FRACTION)
        );
        assert!(interval_60hz - wait_60hz > HUAWEI_MIN_RENDER_HEADROOM);
    }
}

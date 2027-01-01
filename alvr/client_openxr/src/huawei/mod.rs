#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;

use alvr_client_core::VideoFrameMetadata;
use alvr_common::{Pose, ViewParams, glam::Quat};
use std::time::{Duration, Instant};

/// Huawei VR Glass physical display and compositor refresh rate (HVRSDK 3.5.x).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_REFRESH_RATE_HZ: f32 = 70.0;

/// Minimum render headroom reserved before the next vsync for swapchain acquire,
/// dual-eye rendering, and frame submission on Huawei VR Glass.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_MIN_RENDER_HEADROOM: Duration = Duration::from_millis(5);

/// Tracking and input polling multiplier relative to the display refresh rate (3x -> 210 Hz at 70 Hz).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_TRACKING_RATE_MULTIPLIER: u32 = 3;

/// Anchors the decoder wait deadline to `frame_wait_end`, reserving at least
/// `HUAWEI_MIN_RENDER_HEADROOM` (5 ms) within `frame_interval` for rendering and submission.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn compute_frame_poll_deadline(frame_wait_end: Instant, frame_interval: Duration) -> Instant {
    frame_wait_end + frame_interval.saturating_sub(HUAWEI_MIN_RENDER_HEADROOM)
}

/// Computes the tracking poll interval (`frame_interval / 3`) for the dedicated Huawei input thread.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn compute_tracking_poll_interval(refresh_rate_hz: f32) -> Duration {
    let effective_hz = if refresh_rate_hz.is_finite() && refresh_rate_hz > 0.0 {
        refresh_rate_hz
    } else {
        HUAWEI_REFRESH_RATE_HZ
    };
    Duration::from_secs_f32(1.0 / effective_hz) / HUAWEI_TRACKING_RATE_MULTIPLIER
}

/// Retains the last valid `VideoFrameMetadata`, preserving previous `foveation_center_shifts`
/// when an incoming metadata record omits them, and falling back to `last_good` when `incoming` is `None`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn retain_video_frame_metadata(
    last_good: &mut VideoFrameMetadata,
    incoming: Option<VideoFrameMetadata>,
) -> VideoFrameMetadata {
    if let Some(metadata) = incoming {
        *last_good = VideoFrameMetadata {
            foveation_center_shifts: metadata
                .foveation_center_shifts
                .or(last_good.foveation_center_shifts),
            ..metadata
        };
    }

    *last_good
}

/// Clamps the decoded frame timestamp against `vsync_time - 1s` so OpenXR runtimes do not
/// reject stale timestamps during prolonged frame reuse, matching `stream.rs`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn clamp_openxr_display_time(frame_timestamp: Duration, vsync_time: Duration) -> Duration {
    Duration::max(
        frame_timestamp,
        vsync_time.saturating_sub(Duration::from_secs(1)),
    )
}

/// Snapshot of the latest render-loop frame timing used as a fallback clock source
/// for the dedicated tracking thread if `xr_runtime_now` is unavailable.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub struct FrameTimingSnapshot {
    pub display_time: Duration,
    pub frame_interval: Duration,
    pub frame_wait_end: Instant,
}

/// Estimates a monotonic OpenXR timestamp for the dedicated input thread.
/// Uses `runtime_now` when available, otherwise extrapolates from the latest render frame timing.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn estimate_input_thread_poll_timestamp(
    runtime_now: Option<Duration>,
    frame_timing: Option<FrameTimingSnapshot>,
    now: Instant,
    last_poll_timestamp: &mut Option<Duration>,
) -> Option<Duration> {
    let candidate = if let Some(runtime_now) = runtime_now {
        runtime_now
    } else {
        let timing = frame_timing?;
        let base = timing.display_time.saturating_sub(timing.frame_interval);
        let elapsed = now.saturating_duration_since(timing.frame_wait_end);
        let extrapolated = base.saturating_add(elapsed);
        if extrapolated.is_zero() && !timing.display_time.is_zero() {
            Duration::from_nanos(1)
        } else {
            extrapolated
        }
    };

    let monotonic = match *last_poll_timestamp {
        Some(prev) => candidate.max(prev),
        None => candidate,
    };
    *last_poll_timestamp = Some(monotonic);
    Some(monotonic)
}

/// Writes a diagnostic milestone or error directly to Android's crash log buffer (`logcat -b crash`)
/// so startup failures remain visible on HarmonyOS devices where `persist.log.tag=M` silences main logs.
#[cfg(target_os = "android")]
pub fn diag_log(message: &str) {
    use std::ffi::CString;

    const LOG_ID_CRASH: libc::c_int = 4;
    const ANDROID_LOG_ERROR: libc::c_int = 6;

    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_buf_write(
            buf_id: libc::c_int,
            prio: libc::c_int,
            tag: *const libc::c_char,
            text: *const libc::c_char,
        ) -> libc::c_int;
    }

    let sanitized = message.replace('\0', " ");
    if let Ok(c_msg) = CString::new(sanitized) {
        unsafe {
            __android_log_buf_write(
                LOG_ID_CRASH,
                ANDROID_LOG_ERROR,
                c"alvr_diag".as_ptr(),
                c_msg.as_ptr(),
            );
        }
    }
}

/// Huawei's legacy OpenXR runtime reports its calibrated 95°x95° symmetric optical FoV, while
/// `xrLocateViews` vs `xrLocateSpace(VIEW, STAGE)` can have a large vertical origin mismatch
/// (~1.37 m stage floor height). Centering the eyes symmetrically at `(±IPD/2, 0, 0)` with
/// identity orientation gives SteamVR's `SetDisplayEyeToHead` exact head-local IPD and preserves
/// the native symmetric FoV (matching v0.5.0's `ViewsConfig { ipd_m, fov }`).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn orthogonal_views_preserving_fov(views: [ViewParams; 2]) -> [ViewParams; 2] {
    let measured_ipd = (views[0].pose.position - views[1].pose.position).length();
    let half_ipd = if measured_ipd.is_finite() && (0.04..=0.09).contains(&measured_ipd) {
        measured_ipd * 0.5
    } else {
        0.0315
    };

    [
        ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: alvr_common::glam::Vec3::new(-half_ipd, 0.0, 0.0),
            },
            fov: views[0].fov,
        },
        ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: alvr_common::glam::Vec3::new(half_ipd, 0.0, 0.0),
            },
            fov: views[1].fov,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::{Fov, glam::Vec3};

    #[test]
    fn preserves_symmetric_95_deg_fov_and_zeros_eye_orientation() {
        let half_fov = 47.5_f32.to_radians();
        let fov = Fov {
            left: -half_fov,
            right: half_fov,
            up: half_fov,
            down: -half_fov,
        };
        let input = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.1),
                    position: Vec3::new(-0.032, 0.0, 0.0),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.1),
                    position: Vec3::new(0.032, 0.0, 0.0),
                },
                fov,
            },
        ];

        let output = orthogonal_views_preserving_fov(input);
        for eye in 0..2 {
            assert_eq!(output[eye].pose.orientation, Quat::IDENTITY);
            assert_eq!(output[eye].pose.position, input[eye].pose.position);
            assert_eq!(output[eye].fov.left, -half_fov);
            assert_eq!(output[eye].fov.right, half_fov);
            assert_eq!(output[eye].fov.up, half_fov);
            assert_eq!(output[eye].fov.down, -half_fov);
        }
    }

    #[test]
    fn frame_poll_deadline_reserves_at_least_5ms_headroom_from_frame_wait_end() {
        let frame_wait_end = Instant::now();
        let frame_interval = Duration::from_secs_f32(1.0 / HUAWEI_REFRESH_RATE_HZ);

        let deadline = compute_frame_poll_deadline(frame_wait_end, frame_interval);
        let next_vsync = frame_wait_end + frame_interval;
        let remaining_headroom = next_vsync.saturating_duration_since(deadline);

        assert!(deadline > frame_wait_end);
        assert!(remaining_headroom >= HUAWEI_MIN_RENDER_HEADROOM);
        assert_eq!(remaining_headroom, HUAWEI_MIN_RENDER_HEADROOM);
    }

    #[test]
    fn frame_poll_deadline_does_not_underflow_when_frame_interval_is_short() {
        let frame_wait_end = Instant::now();

        assert_eq!(
            compute_frame_poll_deadline(frame_wait_end, Duration::from_millis(4)),
            frame_wait_end
        );
        assert_eq!(
            compute_frame_poll_deadline(frame_wait_end, Duration::ZERO),
            frame_wait_end
        );
    }

    #[test]
    fn tracking_poll_interval_runs_at_3x_refresh_rate() {
        let interval = compute_tracking_poll_interval(HUAWEI_REFRESH_RATE_HZ);
        let expected = Duration::from_secs_f32(1.0 / 70.0) / 3;
        assert_eq!(interval, expected);

        // Non-positive or NaN refresh rates fall back to 70 Hz / 3
        assert_eq!(compute_tracking_poll_interval(0.0), expected);
        assert_eq!(compute_tracking_poll_interval(-70.0), expected);
        assert_eq!(compute_tracking_poll_interval(f32::NAN), expected);
    }

    #[test]
    fn retains_fallback_video_frame_metadata_and_foveation_centers() {
        let initial_views = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.25),
                    position: Vec3::new(-0.031, 1.6, 0.0),
                },
                fov: Fov {
                    left: -0.8,
                    right: 0.8,
                    up: 0.8,
                    down: -0.8,
                },
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.25),
                    position: Vec3::new(0.031, 1.6, 0.0),
                },
                fov: Fov {
                    left: -0.8,
                    right: 0.8,
                    up: 0.8,
                    down: -0.8,
                },
            },
        ];
        let mut last_good = VideoFrameMetadata {
            view_params: [ViewParams::DUMMY; 2],
            foveation_center_shifts: None,
        };

        // Incoming metadata updates last_good
        let first = VideoFrameMetadata {
            view_params: initial_views,
            foveation_center_shifts: Some([[0.1, -0.1], [-0.1, 0.1]]),
        };
        let retained = retain_video_frame_metadata(&mut last_good, Some(first));
        assert_eq!(
            retained.view_params[0].pose.orientation,
            initial_views[0].pose.orientation
        );
        assert_eq!(
            retained.view_params[0].pose.position,
            initial_views[0].pose.position
        );
        assert_eq!(
            retained.foveation_center_shifts,
            first.foveation_center_shifts
        );

        // Missing metadata falls back to last_good
        let fallback = retain_video_frame_metadata(&mut last_good, None);
        assert_eq!(
            fallback.view_params[0].pose.orientation,
            initial_views[0].pose.orientation
        );
        assert_eq!(
            fallback.view_params[0].pose.position,
            initial_views[0].pose.position
        );
        assert_eq!(
            fallback.foveation_center_shifts,
            first.foveation_center_shifts
        );

        // Incoming metadata without foveation shifts updates views while retaining previous shifts
        let updated_views = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.5),
                    position: Vec3::new(-0.031, 1.6, 0.1),
                },
                fov: initial_views[0].fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.5),
                    position: Vec3::new(0.031, 1.6, 0.1),
                },
                fov: initial_views[1].fov,
            },
        ];
        let partial = retain_video_frame_metadata(
            &mut last_good,
            Some(VideoFrameMetadata {
                view_params: updated_views,
                foveation_center_shifts: None,
            }),
        );
        assert_eq!(
            partial.view_params[0].pose.orientation,
            updated_views[0].pose.orientation
        );
        assert_eq!(
            partial.view_params[0].pose.position,
            updated_views[0].pose.position
        );
        assert_eq!(
            partial.foveation_center_shifts,
            first.foveation_center_shifts
        );
    }

    #[test]
    fn clamps_openxr_display_time_against_one_second_lag_floor() {
        let vsync_time = Duration::from_secs(10);

        // Recent decoded timestamp is preserved for ATW
        let recent_ts = Duration::from_millis(9_960);
        assert_eq!(clamp_openxr_display_time(recent_ts, vsync_time), recent_ts);

        // Stale timestamp older than vsync_time - 1s is clamped to vsync_time - 1s
        let stale_ts = Duration::from_secs(8);
        assert_eq!(
            clamp_openxr_display_time(stale_ts, vsync_time),
            Duration::from_secs(9)
        );

        // Early session vsync_time < 1s saturates cleanly without underflow
        let early_vsync = Duration::from_millis(250);
        let early_ts = Duration::from_millis(200);
        assert_eq!(clamp_openxr_display_time(early_ts, early_vsync), early_ts);
    }

    #[test]
    fn estimates_monotonic_input_thread_poll_timestamp() {
        let mut last_poll = None;
        let frame_wait_end = Instant::now();
        let frame_interval = Duration::from_nanos(14_285_714);

        // No runtime clock and no frame timing yet -> None
        assert_eq!(
            estimate_input_thread_poll_timestamp(None, None, frame_wait_end, &mut last_poll),
            None
        );

        // Extrapolates from render frame timing when runtime clock is unavailable
        let timing = FrameTimingSnapshot {
            display_time: Duration::from_millis(1_000),
            frame_interval,
            frame_wait_end,
        };
        let t1 = estimate_input_thread_poll_timestamp(
            None,
            Some(timing),
            frame_wait_end + Duration::from_millis(5),
            &mut last_poll,
        )
        .unwrap();
        let t2 = estimate_input_thread_poll_timestamp(
            None,
            Some(timing),
            frame_wait_end + Duration::from_millis(10),
            &mut last_poll,
        )
        .unwrap();
        assert!(t2 > t1);

        // Runtime clock is used directly and remains monotonic
        let runtime_now = t2 + Duration::from_millis(2);
        let t3 = estimate_input_thread_poll_timestamp(
            Some(runtime_now),
            Some(timing),
            frame_wait_end + Duration::from_millis(12),
            &mut last_poll,
        )
        .unwrap();
        assert_eq!(t3, runtime_now);
    }

    #[test]
    fn recenters_stage_offset_eye_positions_to_symmetric_head_local_ipd() {
        let half_fov = 47.5_f32.to_radians();
        let fov = Fov {
            left: -half_fov,
            right: half_fov,
            up: half_fov,
            down: -half_fov,
        };
        let input = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(-0.037, -1.368, 0.156),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(0.026, -1.368, 0.156),
                },
                fov,
            },
        ];

        let output = orthogonal_views_preserving_fov(input);
        assert!((output[0].pose.position.x + 0.0315).abs() < 1e-4);
        assert!((output[1].pose.position.x - 0.0315).abs() < 1e-4);
        assert_eq!(output[0].pose.position.y, 0.0);
        assert_eq!(output[0].pose.position.z, 0.0);
        assert_eq!(output[1].pose.position.y, 0.0);
        assert_eq!(output[1].pose.position.z, 0.0);
    }
}

#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;

use alvr_common::{Pose, ViewParams, glam::Quat};
use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

/// Huawei VR Glass physical display and compositor refresh rate (HVRSDK 3.5.x).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_REFRESH_RATE_HZ: f32 = 70.0;

/// Fixed headroom reserved from `frame_wait_end + frame_interval` for stereo rendering,
/// GLES flush, and `xrEndFrame` submission on Mali-G76 / HVRSDK 3.5.x.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_FRAME_RENDER_RESERVE: Duration = Duration::from_millis(5);

/// Environment variable to force the acquire/release fallback path on reused frames.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const DISABLE_REUSED_FRAME_SKIP_ENV: &str = "ALVR_HUAWEI_DISABLE_REUSED_FRAME_SKIP";

/// Computes a bounded decoder wait deadline anchored to `frame_wait_end + frame_interval`
/// minus `HUAWEI_FRAME_RENDER_RESERVE`.
///
/// If tracking or earlier work has already consumed the available poll budget, the returned
/// deadline clamps cleanly to `now` (zero remaining wait).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn compute_frame_poll_deadline(
    frame_wait_end: Instant,
    now: Instant,
    frame_interval: Duration,
) -> Instant {
    let poll_budget = frame_interval.saturating_sub(HUAWEI_FRAME_RENDER_RESERVE);
    (frame_wait_end + poll_budget).max(now)
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReusedFrameAction {
    Render,
    SkipAcquireAndRender,
}

/// Tracks whether the current swapchain pair already contains a valid rendered stream frame
/// and whether reused frames may skip swapchain acquire/render/release.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub struct HuaweiSwapchainRenderState {
    has_rendered_valid_frame: bool,
    last_rendered_buffer: Option<usize>,
    skip_reused_frames: bool,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl HuaweiSwapchainRenderState {
    pub fn new(skip_reused_frames: bool) -> Self {
        Self {
            has_rendered_valid_frame: false,
            last_rendered_buffer: None,
            skip_reused_frames,
        }
    }

    pub fn from_env() -> Self {
        let disable_skip = std::env::var(DISABLE_REUSED_FRAME_SKIP_ENV)
            .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
            .unwrap_or(false);
        Self::new(!disable_skip)
    }

    pub fn reset(&mut self) {
        self.has_rendered_valid_frame = false;
        self.last_rendered_buffer = None;
    }

    pub fn disable_reused_frame_skip(&mut self) {
        self.skip_reused_frames = false;
    }

    pub fn action_for_frame(
        &self,
        is_reused: bool,
        hardware_buffer: *mut c_void,
    ) -> ReusedFrameAction {
        if self.skip_reused_frames
            && is_reused
            && self.has_rendered_valid_frame
            && !hardware_buffer.is_null()
            && self.last_rendered_buffer == Some(hardware_buffer as usize)
        {
            ReusedFrameAction::SkipAcquireAndRender
        } else {
            ReusedFrameAction::Render
        }
    }

    pub fn record_rendered_frame(&mut self, hardware_buffer: *mut c_void) {
        if hardware_buffer.is_null() {
            self.reset();
        } else {
            self.has_rendered_valid_frame = true;
            self.last_rendered_buffer = Some(hardware_buffer as usize);
        }
    }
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
    use std::ptr;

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

    #[test]
    fn frame_poll_deadline_reserves_headroom_from_frame_wait_end() {
        let frame_wait_end = Instant::now();
        let frame_interval = Duration::from_secs_f32(1.0 / HUAWEI_REFRESH_RATE_HZ);
        let now = frame_wait_end + Duration::from_millis(2);

        let deadline = compute_frame_poll_deadline(frame_wait_end, now, frame_interval);
        let expected = frame_wait_end + (frame_interval - HUAWEI_FRAME_RENDER_RESERVE);

        assert_eq!(deadline, expected);
        assert!(deadline > now);
        assert_eq!(
            (frame_wait_end + frame_interval).saturating_duration_since(deadline),
            HUAWEI_FRAME_RENDER_RESERVE
        );
    }

    #[test]
    fn frame_poll_deadline_clamps_to_zero_wait_when_tracking_consumes_budget() {
        let frame_wait_end = Instant::now();
        let frame_interval = Duration::from_secs_f32(1.0 / HUAWEI_REFRESH_RATE_HZ);
        let now = frame_wait_end + Duration::from_millis(12);

        let deadline = compute_frame_poll_deadline(frame_wait_end, now, frame_interval);

        assert_eq!(deadline, now);
        assert_eq!(deadline.saturating_duration_since(now), Duration::ZERO);
    }

    #[test]
    fn frame_poll_deadline_handles_interval_shorter_than_reserve() {
        let frame_wait_end = Instant::now();
        let now = frame_wait_end + Duration::from_millis(1);

        let deadline = compute_frame_poll_deadline(frame_wait_end, now, Duration::from_millis(2));

        assert_eq!(deadline, now);
        assert_eq!(deadline.saturating_duration_since(now), Duration::ZERO);
    }

    #[test]
    fn reused_frame_skip_requires_rendered_valid_matching_buffer_and_resets() {
        let mut state = HuaweiSwapchainRenderState::new(true);
        let buf_a = 0x1000 as *mut c_void;
        let buf_b = 0x2000 as *mut c_void;

        // Never skip before a valid frame has been rendered into the swapchain pair.
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::Render
        );
        // Never skip when hardware_buffer is null.
        assert_eq!(
            state.action_for_frame(true, ptr::null_mut()),
            ReusedFrameAction::Render
        );

        // Rendering a null buffer does not mark the swapchain pair as valid.
        state.record_rendered_frame(ptr::null_mut());
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::Render
        );

        // After rendering a valid frame, reused frames with the same buffer skip redraw.
        state.record_rendered_frame(buf_a);
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::SkipAcquireAndRender
        );
        // Fresh frames or different buffers still render.
        assert_eq!(
            state.action_for_frame(false, buf_a),
            ReusedFrameAction::Render
        );
        assert_eq!(
            state.action_for_frame(true, buf_b),
            ReusedFrameAction::Render
        );
        assert_eq!(
            state.action_for_frame(true, ptr::null_mut()),
            ReusedFrameAction::Render
        );

        // Resetting (on StreamingStarted / StreamingStopped / DecoderConfig) requires a fresh render.
        state.reset();
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::Render
        );
    }

    #[test]
    fn reused_frame_runtime_fallback_persists_across_resets() {
        let mut state = HuaweiSwapchainRenderState::new(true);
        let buf_a = 0x1000 as *mut c_void;

        state.record_rendered_frame(buf_a);
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::SkipAcquireAndRender
        );

        state.disable_reused_frame_skip();
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::Render
        );

        state.reset();
        state.record_rendered_frame(buf_a);
        assert_eq!(
            state.action_for_frame(true, buf_a),
            ReusedFrameAction::Render
        );
    }
}

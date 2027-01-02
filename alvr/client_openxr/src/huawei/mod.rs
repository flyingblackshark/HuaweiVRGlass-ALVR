#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(any(target_os = "android", test))]
pub mod power;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;
#[cfg(any(target_os = "android", test))]
pub mod vrsdk_guard;

use alvr_common::{Pose, ViewParams, glam::Quat};

/// Huawei VR Glass physical display and compositor refresh rate (HVRSDK 3.5.x).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_REFRESH_RATE_HZ: f32 = 70.0;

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

/// Selects the initial streaming view parameters when handling `StreamingStarted`.
///
/// While streaming is active, Huawei skips per-frame lobby `xrLocateViews` calls, so
/// `last_lobby_view_params` becomes stale. Only copy `last_lobby_view_params` when
/// transitioning from the lobby (`!was_streaming`); on back-to-back `StreamingStarted`
/// events without an intervening `StreamingStopped`, preserve `last_stream_view_params`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn resolve_stream_start_view_params(
    was_streaming: bool,
    last_lobby_view_params: [ViewParams; 2],
    last_stream_view_params: [ViewParams; 2],
) -> [ViewParams; 2] {
    if was_streaming {
        last_stream_view_params
    } else {
        last_lobby_view_params
    }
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
    fn stream_start_view_params_copies_lobby_only_on_lobby_transition() {
        let fov = Fov {
            left: -0.8,
            right: 0.8,
            up: 0.8,
            down: -0.8,
        };
        let lobby_views = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(-0.032, 1.5, 0.0),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(0.032, 1.5, 0.0),
                },
                fov,
            },
        ];
        let active_stream_views = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.5),
                    position: Vec3::new(-0.031, 1.65, -0.4),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.5),
                    position: Vec3::new(0.031, 1.65, -0.4),
                },
                fov,
            },
        ];
        let refreshed_lobby_views = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.25),
                    position: Vec3::new(-0.032, 1.4, 0.2),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.25),
                    position: Vec3::new(0.032, 1.4, 0.2),
                },
                fov,
            },
        ];

        fn assert_view_params_eq(actual: [ViewParams; 2], expected: [ViewParams; 2]) {
            for eye in 0..2 {
                assert_eq!(actual[eye].pose.orientation, expected[eye].pose.orientation);
                assert_eq!(actual[eye].pose.position, expected[eye].pose.position);
                assert_eq!(actual[eye].fov.left, expected[eye].fov.left);
                assert_eq!(actual[eye].fov.right, expected[eye].fov.right);
                assert_eq!(actual[eye].fov.up, expected[eye].fov.up);
                assert_eq!(actual[eye].fov.down, expected[eye].fov.down);
            }
        }

        // Transitioning from lobby initializes streaming views from the latest lobby views.
        let on_initial_start =
            resolve_stream_start_view_params(false, lobby_views, active_stream_views);
        assert_view_params_eq(on_initial_start, lobby_views);

        // Back-to-back StreamingStarted while already streaming preserves active stream views
        // instead of reverting to stale lobby views.
        let on_restart_while_streaming =
            resolve_stream_start_view_params(true, lobby_views, active_stream_views);
        assert_view_params_eq(on_restart_while_streaming, active_stream_views);

        // After StreamingStopped returns to lobby and refreshes lobby views, a new stream
        // transition picks up the refreshed lobby views.
        let on_restart_after_stop =
            resolve_stream_start_view_params(false, refreshed_lobby_views, active_stream_views);
        assert_view_params_eq(on_restart_after_stop, refreshed_lobby_views);
    }
}

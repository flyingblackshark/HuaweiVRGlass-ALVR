#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(any(target_os = "android", test))]
pub mod power;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;

use alvr_common::{Pose, ViewParams, glam::Quat};

/// Huawei VR Glass physical display and compositor refresh rate (HVRSDK 3.5.x).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_REFRESH_RATE_HZ: f32 = 70.0;

/// Huawei's legacy OpenXR runtime reports its calibrated 95°x95° symmetric optical FoV.
/// Zeroing per-eye cant orientation before forwarding to `alvr_client_core::send_view_params`
/// preserves the native symmetric FoV without expanding it through the canted-view path.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn orthogonal_views_preserving_fov(views: [ViewParams; 2]) -> [ViewParams; 2] {
    views.map(|view| ViewParams {
        pose: Pose {
            orientation: Quat::IDENTITY,
            position: view.pose.position,
        },
        fov: view.fov,
    })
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
}

#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;

use alvr_client_core::video_decoder::VideoDecoderConfig;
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

/// Returns whether an incoming `VideoDecoderConfig` requires (re)creating the video decoder.
///
/// Mirrors `StreamContext::maybe_initialize_decoder`: only recreate when no decoder is active
/// or when the incoming config differs from the currently active config.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn should_recreate_decoder(
    active_config: Option<&VideoDecoderConfig>,
    new_config: &VideoDecoderConfig,
) -> bool {
    active_config != Some(new_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::{Fov, glam::Vec3};
    use alvr_session::{CodecType, MediacodecPropType, MediacodecProperty};

    fn sample_decoder_config() -> VideoDecoderConfig {
        VideoDecoderConfig {
            codec: CodecType::H264,
            force_software_decoder: false,
            max_buffering_frames: 2.0,
            buffering_history_weight: 0.9,
            configured_frame_size: Some((2160, 1080)),
            options: vec![(
                "low-latency".to_string(),
                MediacodecProperty {
                    ty: MediacodecPropType::Int32,
                    value: "1".to_string(),
                },
            )],
            config_buffer: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42],
        }
    }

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
    fn decoder_config_accepts_initial_config() {
        let config = sample_decoder_config();
        assert!(should_recreate_decoder(None, &config));
    }

    #[test]
    fn decoder_config_skips_identical_config() {
        let active = sample_decoder_config();
        let incoming = active.clone();
        assert!(!should_recreate_decoder(Some(&active), &incoming));
    }

    #[test]
    fn decoder_config_recreates_when_codec_changes() {
        let active = sample_decoder_config();
        let mut incoming = active.clone();
        incoming.codec = CodecType::Hevc;
        assert!(should_recreate_decoder(Some(&active), &incoming));
    }

    #[test]
    fn decoder_config_recreates_when_config_buffer_changes() {
        let active = sample_decoder_config();
        let mut incoming = active.clone();
        incoming.config_buffer = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x64];
        assert!(should_recreate_decoder(Some(&active), &incoming));
    }

    #[test]
    fn decoder_config_recreates_when_options_change() {
        let active = sample_decoder_config();
        let mut incoming = active.clone();
        incoming.options.push((
            "operating-rate".to_string(),
            MediacodecProperty {
                ty: MediacodecPropType::Int32,
                value: "90".to_string(),
            },
        ));
        assert!(should_recreate_decoder(Some(&active), &incoming));
    }

    #[test]
    fn decoder_config_reinitializes_after_disconnect_clears_active_config() {
        let mut active = Some(sample_decoder_config());
        let incoming = sample_decoder_config();
        assert!(!should_recreate_decoder(active.as_ref(), &incoming));

        // Simulate StreamingStopped / StreamingStarted clearing the stored decoder.
        active = None;
        assert!(should_recreate_decoder(active.as_ref(), &incoming));
    }
}

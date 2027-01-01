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

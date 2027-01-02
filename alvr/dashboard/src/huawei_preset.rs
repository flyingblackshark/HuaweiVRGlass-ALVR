use crate::dashboard::components::presets::schema::{
    HigherOrderChoiceOption, HigherOrderChoiceSchema, PresetModifier, PresetModifierOperation,
    PresetSchemaNode,
};
use settings_schema::ChoiceControlType;
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

fn string_modifier(target_path: &str, value: &str) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        operation: PresetModifierOperation::Assign(serde_json::Value::String(value.into())),
    }
}

fn num_modifier(target_path: &str, value: &str) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        operation: PresetModifierOperation::Assign(serde_json::Value::Number(
            serde_json::Number::from_str(value).unwrap(),
        )),
    }
}

fn bool_modifier(target_path: &str, value: bool) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        operation: PresetModifierOperation::Assign(serde_json::Value::Bool(value)),
    }
}

pub fn huawei_vr_glass_modifiers() -> Vec<PresetModifier> {
    vec![
        string_modifier(
            "session_settings.video.transcoding_view_resolution.variant",
            "Scale",
        ),
        num_modifier(
            "session_settings.video.transcoding_view_resolution.Scale",
            "1.0",
        ),
        string_modifier(
            "session_settings.video.emulated_headset_view_resolution.variant",
            "Scale",
        ),
        num_modifier(
            "session_settings.video.emulated_headset_view_resolution.Scale",
            "1.0",
        ),
        num_modifier("session_settings.video.preferred_fps", "70.0"),
        string_modifier("session_settings.video.preferred_codec.variant", "H264"),
        string_modifier("session_settings.video.bitrate.mode.variant", "Adaptive"),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.saturation_multiplier",
            "0.95",
        ),
        bool_modifier(
            "session_settings.video.bitrate.mode.Adaptive.max_throughput_mbps.enabled",
            true,
        ),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.max_throughput_mbps.content",
            "14",
        ),
        bool_modifier(
            "session_settings.video.bitrate.mode.Adaptive.min_throughput_mbps.enabled",
            true,
        ),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.min_throughput_mbps.content",
            "4",
        ),
        bool_modifier(
            "session_settings.video.bitrate.mode.Adaptive.max_network_latency_ms.enabled",
            false,
        ),
        bool_modifier(
            "session_settings.video.bitrate.mode.Adaptive.decoder_latency_limiter.enabled",
            true,
        ),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.decoder_latency_limiter.content.max_decoder_latency_ms",
            "20",
        ),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.decoder_latency_limiter.content.latency_overstep_frames",
            "30",
        ),
        num_modifier(
            "session_settings.video.bitrate.mode.Adaptive.decoder_latency_limiter.content.latency_overstep_multiplier",
            "0.9",
        ),
        bool_modifier("session_settings.video.foveated_encoding.enabled", true),
        num_modifier(
            "session_settings.video.foveated_encoding.content.center_size.content[0]",
            "0.5",
        ),
        num_modifier(
            "session_settings.video.foveated_encoding.content.center_size.content[1]",
            "0.5",
        ),
        num_modifier(
            "session_settings.video.foveated_encoding.content.center_shift.content[0]",
            "0.0",
        ),
        num_modifier(
            "session_settings.video.foveated_encoding.content.center_shift.content[1]",
            "0.0",
        ),
        num_modifier(
            "session_settings.video.foveated_encoding.content.edge_ratio.content[0]",
            "4.0",
        ),
        num_modifier(
            "session_settings.video.foveated_encoding.content.edge_ratio.content[1]",
            "4.0",
        ),
        num_modifier("session_settings.video.max_buffering_frames", "1.0"),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.video.variant",
            "Tcp",
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.game_audio.variant",
            "Tcp",
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.microphone.variant",
            "Tcp",
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.tracking.variant",
            "Tcp",
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.haptics.variant",
            "Tcp",
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.statistics.variant",
            "Tcp",
        ),
        num_modifier(
            "session_settings.connection.max_queued_server_video_frames",
            "1",
        ),
        bool_modifier("session_settings.connection.avoid_video_glitching", true),
    ]
}

fn default_device_modifiers() -> Vec<PresetModifier> {
    vec![
        string_modifier(
            "session_settings.video.transcoding_view_resolution.variant",
            "Absolute",
        ),
        num_modifier(
            "session_settings.video.transcoding_view_resolution.Absolute.width",
            "2144",
        ),
        bool_modifier(
            "session_settings.video.transcoding_view_resolution.Absolute.height.set",
            false,
        ),
        string_modifier(
            "session_settings.video.emulated_headset_view_resolution.variant",
            "Absolute",
        ),
        num_modifier(
            "session_settings.video.emulated_headset_view_resolution.Absolute.width",
            "2144",
        ),
        bool_modifier(
            "session_settings.video.emulated_headset_view_resolution.Absolute.height.set",
            false,
        ),
        num_modifier("session_settings.video.preferred_fps", "72.0"),
        string_modifier("session_settings.video.preferred_codec.variant", "H264"),
        string_modifier(
            "session_settings.video.bitrate.mode.variant",
            "ConstantMbps",
        ),
        num_modifier("session_settings.video.bitrate.mode.ConstantMbps", "30"),
        bool_modifier("session_settings.video.foveated_encoding.enabled", true),
        num_modifier("session_settings.video.max_buffering_frames", "2.0"),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.video.variant",
            "Udp",
        ),
        num_modifier(
            "session_settings.connection.max_queued_server_video_frames",
            "1024",
        ),
        bool_modifier("session_settings.connection.avoid_video_glitching", false),
    ]
}

pub fn device_preset_schema() -> PresetSchemaNode {
    PresetSchemaNode::HigherOrderChoice(HigherOrderChoiceSchema {
        name: "Device preset".into(),
        strings: HashMap::from([(
            "help".into(),
            "Select Huawei VR Glass to apply the verified 1.0x scale, 70 Hz, H.264, adaptive 4-14 Mbps with decoder latency limiting, TCP, 1-frame buffering, and balanced foveated encoding profile.".into(),
        )]),
        flags: HashSet::from(["steamvr-restart".into()]),
        options: vec![
            HigherOrderChoiceOption {
                display_name: "Huawei VR Glass".into(),
                modifiers: huawei_vr_glass_modifiers(),
                content: None,
            },
            HigherOrderChoiceOption {
                display_name: "Default".into(),
                modifiers: default_device_modifiers(),
                content: None,
            },
        ],
        default_option_display_name: "Huawei VR Glass".into(),
        gui: ChoiceControlType::ButtonGroup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_packets::{PathSegment, parse_path};
    use alvr_session::{BitrateMode, CodecType, FrameSize, SessionConfig, SocketTransport};
    use settings_schema::Switch;

    fn assert_huawei_vr_glass_profile(settings: &alvr_session::Settings) {
        assert!(matches!(
            settings.video.transcoding_view_resolution,
            FrameSize::Scale(scale) if (scale - 1.0).abs() < f32::EPSILON
        ));
        assert!(matches!(
            settings.video.emulated_headset_view_resolution,
            FrameSize::Scale(scale) if (scale - 1.0).abs() < f32::EPSILON
        ));
        assert_eq!(settings.video.preferred_fps, 70.0);
        assert_eq!(settings.video.preferred_codec, CodecType::H264);
        assert!(matches!(
            settings.video.bitrate.mode,
            BitrateMode::Adaptive {
                max_throughput_mbps: Switch::Enabled(14),
                min_throughput_mbps: Switch::Enabled(4),
                max_network_latency_ms: Switch::Disabled,
                decoder_latency_limiter: Switch::Enabled(ref limiter),
                ..
            } if limiter.max_decoder_latency_ms == 20
                && limiter.latency_overstep_frames == 30
                && (limiter.latency_overstep_multiplier - 0.9).abs() < f32::EPSILON
        ));
        assert!(matches!(
            settings.video.foveated_encoding,
            Switch::Enabled(ref config)
                if config.center_size == [0.5, 0.5]
                    && config.center_shift == [0.0, 0.0]
                    && config.edge_ratio == [4.0, 4.0]
        ));
        assert_eq!(settings.video.max_buffering_frames, 1.0);
        assert_eq!(settings.connection.max_queued_server_video_frames, 1);
        assert!(!settings.connection.preferred_stream_transports.any_udp());
        assert!(matches!(
            settings.connection.preferred_stream_transports.video,
            SocketTransport::Tcp
        ));
        assert!(matches!(
            settings.connection.preferred_stream_transports.tracking,
            SocketTransport::Tcp
        ));
    }

    #[test]
    fn default_session_config_uses_huawei_vr_glass_profile_out_of_the_box() {
        let settings = SessionConfig::default().to_settings();
        assert_huawei_vr_glass_profile(&settings);
    }

    #[test]
    fn huawei_vr_glass_preset_applies_verified_profile_to_session_config() {
        let mut session_json = serde_json::to_value(SessionConfig::default()).unwrap();

        for modifier in huawei_vr_glass_modifiers() {
            let path = parse_path(&modifier.target_path).unwrap();
            let PresetModifierOperation::Assign(value) = modifier.operation;

            let mut cursor = &mut session_json;
            for segment in path {
                cursor = match segment {
                    PathSegment::Name(name) => cursor.get_mut(&name).unwrap_or_else(|| {
                        panic!("missing JSON field `{name}` in {}", modifier.target_path)
                    }),
                    PathSegment::Index(idx) => cursor.get_mut(idx).unwrap(),
                };
            }
            *cursor = value;
        }

        let updated: SessionConfig = serde_json::from_value(session_json).unwrap();
        let updated_settings = updated.to_settings();
        assert_huawei_vr_glass_profile(&updated_settings);
        assert!(updated_settings.connection.avoid_video_glitching);
    }
}

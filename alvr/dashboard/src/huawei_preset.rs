use crate::dashboard::components::presets::schema::{
    HigherOrderChoiceOption, HigherOrderChoiceSchema, PresetModifier, PresetModifierOperation,
    PresetSchemaNode,
};
use alvr_session::huawei_profile;
use settings_schema::ChoiceControlType;
use std::collections::{HashMap, HashSet};

fn string_modifier(target_path: &str, value: &str) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        operation: PresetModifierOperation::Assign(serde_json::Value::String(value.into())),
    }
}

fn value_modifier(target_path: &str, value: serde_json::Value) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        operation: PresetModifierOperation::Assign(value),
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
        value_modifier(
            "session_settings.video.transcoding_view_resolution.Scale",
            serde_json::json!(huawei_profile::HUAWEI_VIEW_RESOLUTION_SCALE),
        ),
        string_modifier(
            "session_settings.video.emulated_headset_view_resolution.variant",
            "Scale",
        ),
        value_modifier(
            "session_settings.video.emulated_headset_view_resolution.Scale",
            serde_json::json!(huawei_profile::HUAWEI_VIEW_RESOLUTION_SCALE),
        ),
        value_modifier(
            "session_settings.video.preferred_fps",
            serde_json::json!(huawei_profile::HUAWEI_PREFERRED_FPS),
        ),
        string_modifier("session_settings.video.preferred_codec.variant", "H264"),
        string_modifier(
            "session_settings.video.bitrate.mode.variant",
            "ConstantMbps",
        ),
        value_modifier(
            "session_settings.video.bitrate.mode.ConstantMbps",
            serde_json::json!(huawei_profile::HUAWEI_BITRATE_CONSTANT_MBPS),
        ),
        bool_modifier(
            "session_settings.video.foveated_encoding.enabled",
            huawei_profile::HUAWEI_FOVEATED_ENCODING_ENABLED,
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.center_size.content[0]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_CENTER_SIZE[0]),
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.center_size.content[1]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_CENTER_SIZE[1]),
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.center_shift.content[0]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_CENTER_SHIFT[0]),
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.center_shift.content[1]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_CENTER_SHIFT[1]),
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.edge_ratio.content[0]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_EDGE_RATIO[0]),
        ),
        value_modifier(
            "session_settings.video.foveated_encoding.content.edge_ratio.content[1]",
            serde_json::json!(huawei_profile::HUAWEI_FOVEATED_EDGE_RATIO[1]),
        ),
        value_modifier(
            "session_settings.video.max_buffering_frames",
            serde_json::json!(huawei_profile::HUAWEI_MAX_BUFFERING_FRAMES),
        ),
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
        value_modifier(
            "session_settings.connection.max_queued_server_video_frames",
            serde_json::json!(huawei_profile::HUAWEI_MAX_QUEUED_SERVER_VIDEO_FRAMES),
        ),
    ]
}

fn default_device_modifiers() -> Vec<PresetModifier> {
    vec![
        string_modifier(
            "session_settings.video.transcoding_view_resolution.variant",
            "Absolute",
        ),
        value_modifier(
            "session_settings.video.transcoding_view_resolution.Absolute.width",
            serde_json::json!(2144),
        ),
        bool_modifier(
            "session_settings.video.transcoding_view_resolution.Absolute.height.set",
            false,
        ),
        string_modifier(
            "session_settings.video.emulated_headset_view_resolution.variant",
            "Absolute",
        ),
        value_modifier(
            "session_settings.video.emulated_headset_view_resolution.Absolute.width",
            serde_json::json!(2144),
        ),
        bool_modifier(
            "session_settings.video.emulated_headset_view_resolution.Absolute.height.set",
            false,
        ),
        value_modifier(
            "session_settings.video.preferred_fps",
            serde_json::json!(72.0),
        ),
        string_modifier("session_settings.video.preferred_codec.variant", "H264"),
        string_modifier(
            "session_settings.video.bitrate.mode.variant",
            "ConstantMbps",
        ),
        value_modifier(
            "session_settings.video.bitrate.mode.ConstantMbps",
            serde_json::json!(30),
        ),
        bool_modifier("session_settings.video.foveated_encoding.enabled", true),
        value_modifier(
            "session_settings.video.max_buffering_frames",
            serde_json::json!(2.0),
        ),
        string_modifier(
            "session_settings.connection.preferred_stream_transports.video.variant",
            "Udp",
        ),
        value_modifier(
            "session_settings.connection.max_queued_server_video_frames",
            serde_json::json!(1024),
        ),
    ]
}

pub fn device_preset_schema() -> PresetSchemaNode {
    PresetSchemaNode::HigherOrderChoice(HigherOrderChoiceSchema {
        name: "Device preset".into(),
        strings: HashMap::from([(
            "help".into(),
            "Select Huawei VR Glass to apply the verified 1.0x scale, 70 Hz, H.264, 14 Mbps, TCP, 1-frame buffering, and balanced foveated encoding profile.".into(),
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
            BitrateMode::ConstantMbps(14)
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
        assert_huawei_vr_glass_profile(&updated.to_settings());
    }
}

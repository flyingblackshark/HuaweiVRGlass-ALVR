pub mod huawei_profile;
mod settings;

pub use huawei_profile::{apply_huawei_vr_glass_defaults, huawei_session_settings_default};
pub use settings::*;
pub use settings_schema;

use alvr_common::{
    ALVR_VERSION, ConnectionState, ToAny,
    anyhow::{Result, bail},
    semver::Version,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json as json;
use settings_schema::{NumberType, SchemaNode};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

pub const PAIRING_PIN_LENGTH: usize = 6;

pub fn generate_pairing_pin() -> String {
    let mut rng = rand::rng();
    format!("{:06}", rng.random_range(0..1_000_000u32))
}

pub fn is_valid_pairing_pin(pin: &str) -> bool {
    pin.len() == PAIRING_PIN_LENGTH && pin.bytes().all(|b| b.is_ascii_digit())
}

pub fn normalize_pairing_pin(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if is_valid_pairing_pin(trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(format!("PIN 码必须为 {PAIRING_PIN_LENGTH} 位数字"))
    }
}

pub fn verify_pairing_pin(expected: &str, provided: &str) -> bool {
    let expected = expected.trim();
    let provided = provided.trim();
    if !is_valid_pairing_pin(expected) || !is_valid_pairing_pin(provided) {
        return false;
    }

    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(provided.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

// SessionSettings is similar to Settings but it contains every branch, even unused ones. This is
// the settings representation that the UI uses.
pub type SessionSettings = settings::SettingsDefault;

// Stores client-negotiated streaming parameters that are needed by C++ before
// InitializeStreaming() is called (HMD device registration). Settings-derived fields are read
// directly from the settings section of session.json and do not need to be duplicated here.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct SteamvrHmdInitConfig {
    pub eye_resolution_width: u32,
    pub eye_resolution_height: u32,
    pub target_eye_resolution_width: u32,
    pub target_eye_resolution_height: u32,
    pub refresh_rate: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientConnectionConfig {
    pub display_name: String,
    pub current_ip: Option<IpAddr>,
    pub manual_ips: HashSet<IpAddr>,
    pub trusted: bool,
    pub connection_state: ConnectionState,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SessionConfig {
    pub server_version: Version,
    // The hashmap key is the hostname
    pub client_connections: HashMap<String, ClientConnectionConfig>,
    pub session_settings: SessionSettings,
    pub restart_settings_hash: u64,
    pub steamvr_hmd_init_config: SteamvrHmdInitConfig,
    #[serde(default = "generate_pairing_pin")]
    pub pairing_pin: String,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            server_version: ALVR_VERSION.clone(),
            client_connections: HashMap::new(),
            session_settings: huawei_profile::huawei_session_settings_default(),
            restart_settings_hash: 0,
            steamvr_hmd_init_config: SteamvrHmdInitConfig {
                // avoid realistic resolutions, as on first start, on Linux, it
                // could trigger direct mode on an existing monitor
                eye_resolution_width: 800,
                eye_resolution_height: 900,
                target_eye_resolution_width: 800,
                target_eye_resolution_height: 900,
                refresh_rate: 60,
            },
            pairing_pin: generate_pairing_pin(),
        }
    }
}

impl SessionConfig {
    // If json_value is not a valid representation of SessionConfig (because of version upgrade),
    // use some fuzzy logic to extrapolate as much information as possible.
    // Since SessionConfig cannot have a schema (because SessionSettings would need to also have a
    // schema, but it is generated out of our control), we only do basic name checking on fields and
    // deserialization will fail if the type of values does not match. Because of this,
    // `session_settings` must be handled separately to do a better job of retrieving data using the
    // settings schema.
    pub fn merge_from_json(&mut self, json_value: &json::Value) -> Result<()> {
        const SESSION_SETTINGS_STR: &str = "session_settings";

        if let Ok(mut session_desc) = json::from_value::<SessionConfig>(json_value.clone()) {
            if !is_valid_pairing_pin(&session_desc.pairing_pin) {
                session_desc.pairing_pin = generate_pairing_pin();
            }
            *self = session_desc;
            return Ok(());
        }

        let mut json_value = json_value.clone();
        if let Some(sink) =
            json_value.pointer_mut("/session_settings/headset/face_tracking/content/sink")
            && sink.get("social_presence").is_none()
            && matches!(
                sink.get("variant").and_then(json::Value::as_str),
                Some("VrchatEyeOsc" | "VrcFaceTracking")
            )
        {
            let social_presence = sink.take();
            *sink = json::json!({
                "social_presence": { "enabled": true, "content": social_presence },
                "eye_tracked_foveated_encoding": false,
            });
        }

        // Note: unwrap is safe because current session is expected to serialize correctly
        let old_session_json = json::to_value(self.clone()).unwrap();
        let old_session_fields = old_session_json.as_object().unwrap();

        let maybe_session_settings_json =
            json_value
                .get(SESSION_SETTINGS_STR)
                .map(|new_session_settings_json| {
                    extrapolate_session_settings_from_session_settings(
                        &old_session_fields[SESSION_SETTINGS_STR],
                        new_session_settings_json,
                        &Settings::schema(settings::session_settings_default()),
                    )
                });

        let new_fields = old_session_fields
            .iter()
            .map(|(name, json_field_value)| {
                let new_json_field_value = if name == SESSION_SETTINGS_STR {
                    json::to_value(huawei_profile::huawei_session_settings_default()).unwrap()
                } else {
                    json_value.get(name).unwrap_or(json_field_value).clone()
                };
                (name.clone(), new_json_field_value)
            })
            .collect();
        // Failure to extrapolate other session_desc fields is not notified.
        let mut session_desc_mut =
            json::from_value::<SessionConfig>(json::Value::Object(new_fields)).unwrap_or_default();
        if !is_valid_pairing_pin(&session_desc_mut.pairing_pin) {
            session_desc_mut.pairing_pin = generate_pairing_pin();
        }

        match maybe_session_settings_json
            .to_any()
            .and_then(|s| serde_json::from_value::<SessionSettings>(s).map_err(|e| e.into()))
        {
            Ok(session_settings) => {
                session_desc_mut.session_settings = session_settings;
                *self = session_desc_mut;
                Ok(())
            }
            Err(e) => {
                *self = session_desc_mut;

                bail!("Error while deserializing extrapolated session settings: {e}")
            }
        }
    }

    pub fn to_settings(&self) -> Settings {
        let session_settings_json = json::to_value(&self.session_settings).unwrap();
        let schema = Settings::schema(settings::session_settings_default());

        json::from_value::<Settings>(json_session_settings_to_settings(
            &session_settings_json,
            &schema,
        ))
        .map_err(|e| dbg!(e))
        .unwrap()
    }
}

// Current data extrapolation strategy: match both field name and value type exactly.
// Integer bounds are not validated, if they do not match the schema, deserialization will fail and
// all data is lost.
// Future strategies: check if value respects schema constraints, fuzzy field name matching, accept
// integer to float and float to integer, tree traversal.
fn extrapolate_session_settings_from_session_settings(
    old_session_settings: &json::Value,
    new_session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section {
            entries,
            gui_collapsible,
        } => json::Value::Object({
            let mut entries: json::Map<String, json::Value> = entries
                .iter()
                .map(|named_entry| {
                    let value_json = extrapolate_session_settings_from_session_settings(
                        &old_session_settings[&named_entry.name],
                        &new_session_settings[&named_entry.name],
                        &named_entry.content,
                    );
                    (named_entry.name.clone(), value_json)
                })
                .collect();

            if *gui_collapsible {
                let collapsed_json = if new_session_settings["gui_collapsed"].is_boolean() {
                    new_session_settings["gui_collapsed"].clone()
                } else {
                    old_session_settings["gui_collapsed"].clone()
                };
                entries.insert("gui_collapsed".into(), collapsed_json);
            }

            entries
        }),

        SchemaNode::Choice { variants, .. } => {
            let variant_json = json::from_value(new_session_settings["variant"].clone())
                .ok()
                .filter(|variant_str| {
                    variants
                        .iter()
                        .any(|named_entry| *variant_str == named_entry.name)
                })
                .map_or_else(
                    || old_session_settings["variant"].clone(),
                    json::Value::String,
                );

            let mut fields: json::Map<_, _> = variants
                .iter()
                .filter_map(|named_entry| {
                    named_entry.content.as_ref().map(|data_schema| {
                        let value_json = extrapolate_session_settings_from_session_settings(
                            &old_session_settings[&named_entry.name],
                            &new_session_settings[&named_entry.name],
                            data_schema,
                        );
                        (named_entry.name.clone(), value_json)
                    })
                })
                .collect();
            fields.insert("variant".into(), variant_json);

            json::Value::Object(fields)
        }

        SchemaNode::Optional { content, .. } => {
            let set_value = new_session_settings["set"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["set"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "set": set_value,
                "content": content_json
            })
        }

        SchemaNode::Switch { content, .. } => {
            let enabled = new_session_settings["enabled"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["enabled"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "enabled": enabled,
                "content": content_json
            })
        }

        SchemaNode::Boolean { .. } => {
            if new_session_settings.is_boolean() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Number { ty, .. } => {
            if let Some(value) = new_session_settings.as_f64() {
                match ty {
                    NumberType::UnsignedInteger => json::Value::from(value.abs() as u64),
                    NumberType::SignedInteger => json::Value::from(value as i64),
                    NumberType::Float => new_session_settings.clone(),
                }
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Text { .. } => {
            if new_session_settings.is_string() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Array(array_schema) => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let array_vec = array_schema
                .iter()
                .enumerate()
                .map(|(idx, schema)| {
                    extrapolate_session_settings_from_session_settings(
                        &old_session_settings["content"][idx],
                        &new_session_settings["content"][idx],
                        schema,
                    )
                })
                .collect::<Vec<_>>();

            json::json!({
                "gui_collapsed": gui_collapsed,
                "content": array_vec
            })
        }

        SchemaNode::Vector {
            default_element, ..
        } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let element_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["element"],
                &new_session_settings["element"],
                default_element,
            );

            let content_json =
                json::from_value::<Vec<json::Value>>(new_session_settings["content"].clone())
                    .ok()
                    .map(|vec| {
                        vec.iter()
                            .enumerate()
                            .map(|(idx, new_element)| {
                                extrapolate_session_settings_from_session_settings(
                                    &old_session_settings["content"]
                                        .get(idx)
                                        .cloned()
                                        .unwrap_or_else(|| element_json.clone()),
                                    new_element,
                                    default_element,
                                )
                            })
                            .collect()
                    })
                    .map_or_else(
                        || old_session_settings["content"].clone(),
                        json::Value::Array,
                    );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "element": element_json,
                "content": content_json
            })
        }

        SchemaNode::Dictionary { default_value, .. } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let key_str = new_session_settings["key"]
                .as_str()
                .unwrap_or_else(|| old_session_settings["key"].as_str().unwrap());

            let value_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["value"],
                &new_session_settings["value"],
                default_value,
            );

            let content_json = json::from_value::<HashMap<String, json::Value>>(
                new_session_settings["content"].clone(),
            )
            .ok()
            .map(|map| {
                map.iter()
                    .map(|(key, new_value)| {
                        let value = extrapolate_session_settings_from_session_settings(
                            &old_session_settings["content"]
                                .get(key)
                                .cloned()
                                .unwrap_or_else(|| value_json.clone()),
                            new_value,
                            default_value,
                        );
                        (key, value)
                    })
                    .map(|(key, value)| {
                        json::Value::Array(vec![json::Value::String(key.clone()), value])
                    })
                    .collect()
            })
            .map_or_else(
                || old_session_settings["content"].clone(),
                json::Value::Array,
            );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "key": key_str,
                "value": value_json,
                "content": content_json
            })
        }
        _ => unreachable!(),
    }
}

// session_settings does not get validated here, it must be already valid
fn json_session_settings_to_settings(
    session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section { entries, .. } => json::Value::Object(
            entries
                .iter()
                .map(|named_entry| {
                    (
                        named_entry.name.clone(),
                        json_session_settings_to_settings(
                            &session_settings[&named_entry.name],
                            &named_entry.content,
                        ),
                    )
                })
                .collect(),
        ),

        SchemaNode::Choice { variants, .. } => {
            let variant = session_settings["variant"].as_str().unwrap();
            let maybe_content = variants
                .iter()
                .find(|named_entry| named_entry.name == variant)
                .and_then(|named_entry| named_entry.content.as_ref())
                .map(|data_schema| {
                    json_session_settings_to_settings(&session_settings[variant], data_schema)
                });
            if let Some(content) = maybe_content {
                json::json!({ variant: content })
            } else {
                json::Value::String(variant.to_owned())
            }
        }

        SchemaNode::Optional { content, .. } => {
            if session_settings["set"].as_bool().unwrap() {
                json_session_settings_to_settings(&session_settings["content"], content)
            } else {
                json::Value::Null
            }
        }

        SchemaNode::Switch { content, .. } => {
            if session_settings["enabled"].as_bool().unwrap() {
                let content =
                    json_session_settings_to_settings(&session_settings["content"], content);

                json::json!({ "Enabled": content })
            } else {
                json::Value::String("Disabled".into())
            }
        }

        SchemaNode::Boolean { .. } | SchemaNode::Number { .. } | SchemaNode::Text { .. } => {
            session_settings.clone()
        }

        SchemaNode::Array(array_schema) => json::Value::Array(
            array_schema
                .iter()
                .enumerate()
                .map(|(idx, element_schema)| {
                    json_session_settings_to_settings(
                        &session_settings["content"][idx],
                        element_schema,
                    )
                })
                .collect(),
        ),

        SchemaNode::Vector {
            default_element, ..
        } => json::to_value(
            session_settings["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element_json| {
                    json_session_settings_to_settings(element_json, default_element)
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),

        SchemaNode::Dictionary { default_value, .. } => json::to_value(
            json::from_value::<Vec<(String, json::Value)>>(session_settings["content"].clone())
                .unwrap()
                .into_iter()
                .map(|(key, value_json)| {
                    (
                        key,
                        json_session_settings_to_settings(&value_json, default_value),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        _ => unreachable!(),
    }
}

pub fn compute_target_view_resolution(
    resolution: alvr_common::glam::UVec2,
    upscaling: &Option<UpscalingConfig>,
) -> alvr_common::glam::UVec2 {
    let mut target_resolution = resolution.as_vec2();
    if let Some(upscaling) = upscaling {
        target_resolution *= upscaling.upscale_factor;
    }
    target_resolution.as_uvec2()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_target_view_resolution() {
        let base = alvr_common::glam::UVec2::new(1552, 1552);
        assert_eq!(compute_target_view_resolution(base, &None), base);

        let upscaling = Some(UpscalingConfig {
            edge_direction: false,
            edge_threshold: 0.0,
            edge_sharpness: 0.0,
            upscale_factor: 1.5,
        });
        assert_eq!(
            compute_target_view_resolution(base, &upscaling),
            alvr_common::glam::UVec2::new(2328, 2328)
        );
    }

    #[test]
    fn test_manual_session_to_settings() {
        let default = session_settings_default();
        let settings_schema = json::to_value(&default).unwrap();
        let schema = Settings::schema(default);

        let _settings = json::from_value::<Settings>(json_session_settings_to_settings(
            &settings_schema,
            &schema,
        ))
        .err();
    }

    #[test]
    fn test_session_to_settings() {
        let _settings = SessionConfig::default().to_settings();
    }

    #[test]
    fn test_session_extrapolation_trivial() {
        SessionConfig::default()
            .merge_from_json(&json::to_value(SessionConfig::default()).unwrap())
            .unwrap();
    }

    #[test]
    fn test_session_extrapolation_diff() {
        let input_json_string = r#"{
            "session_settings": {
              "fjdshfks": false,
              "video": {
                "preferred_fps": 60.0
              },
              "headset": {
                "gui_collapsed": false,
                "controllers": {
                  "enabled": false
                }
              }
            }
          }"#;

        let mut session = SessionConfig::default();
        session
            .merge_from_json(&json::from_str(input_json_string).unwrap())
            .unwrap();

        let settings = session.to_settings();

        assert_eq!(settings.video.preferred_fps, 60.0);
        assert!(settings.headset.controllers.as_option().is_none());
    }

    #[test]
    fn test_preferred_stream_transports_any_udp() {
        let all_tcp = PreferredStreamTransportsConfig {
            video: SocketTransport::Tcp,
            game_audio: SocketTransport::Tcp,
            microphone: SocketTransport::Tcp,
            tracking: SocketTransport::Tcp,
            haptics: SocketTransport::Tcp,
            statistics: SocketTransport::Tcp,
        };
        assert!(!all_tcp.any_udp());

        let mut with_video_udp = all_tcp;
        with_video_udp.video = SocketTransport::Udp;
        assert!(with_video_udp.any_udp());

        let mut with_stats_udp = all_tcp;
        with_stats_udp.statistics = SocketTransport::Udp;
        assert!(with_stats_udp.any_udp());
    }

    #[test]
    fn test_pairing_pin_generation_and_verification() {
        let pin = generate_pairing_pin();
        assert!(is_valid_pairing_pin(&pin));
        assert!(verify_pairing_pin(&pin, &pin));
        assert!(verify_pairing_pin(&pin, &format!("  {pin}\n")));
        assert!(!verify_pairing_pin(&pin, "00000"));
        assert!(!verify_pairing_pin(&pin, "abcdef"));
        assert!(!verify_pairing_pin("badpin", "badpin"));
        assert_eq!(normalize_pairing_pin(" 012345 "), Ok("012345".to_owned()));
        assert!(normalize_pairing_pin("12345").is_err());
        assert!(normalize_pairing_pin("1234567").is_err());
    }

    #[test]
    fn test_session_default_disables_mdns_and_has_valid_pin() {
        let session = SessionConfig::default();
        assert!(is_valid_pairing_pin(&session.pairing_pin));
        assert!(
            session
                .to_settings()
                .connection
                .client_discovery
                .as_option()
                .is_none()
        );
    }

    #[test]
    fn test_legacy_session_without_pairing_pin_gets_valid_pin() {
        let mut value = json::to_value(SessionConfig::default()).unwrap();
        value.as_object_mut().unwrap().remove("pairing_pin");
        let parsed: SessionConfig = json::from_value(value).unwrap();
        assert!(is_valid_pairing_pin(&parsed.pairing_pin));
    }

    #[test]
    fn test_session_settings_default_preserves_upstream_defaults() {
        let defaults = session_settings_default();

        assert!(matches!(
            defaults.video.transcoding_view_resolution.variant,
            FrameSizeDefaultVariant::Absolute
        ));
        assert_eq!(
            defaults.video.transcoding_view_resolution.Absolute.width,
            2144
        );
        assert_eq!(
            defaults
                .video
                .transcoding_view_resolution
                .Absolute
                .height
                .content,
            1072
        );
        assert!(matches!(
            defaults.video.emulated_headset_view_resolution.variant,
            FrameSizeDefaultVariant::Absolute
        ));
        assert_eq!(defaults.video.preferred_fps, 72.0);
        assert_eq!(defaults.video.max_buffering_frames, 2.0);
        assert_eq!(defaults.video.bitrate.mode.ConstantMbps, 30);
        assert_eq!(
            defaults.video.foveated_encoding.content.center_size.content,
            [0.45, 0.4]
        );
        assert_eq!(
            defaults
                .video
                .foveated_encoding
                .content
                .center_shift
                .content,
            [0.4, 0.1]
        );
        assert_eq!(
            defaults.video.foveated_encoding.content.edge_ratio.content,
            [4.0, 5.0]
        );
        assert!(matches!(
            defaults
                .connection
                .preferred_stream_transports
                .video
                .variant,
            SocketTransportDefaultVariant::Udp
        ));
        assert!(matches!(
            defaults
                .connection
                .preferred_stream_transports
                .tracking
                .variant,
            SocketTransportDefaultVariant::Udp
        ));
        assert!(defaults.connection.client_discovery.enabled);
        assert_eq!(defaults.connection.max_queued_server_video_frames, 1024);
    }

    #[test]
    fn test_huawei_overlay_applies_verified_defaults_on_session_init() {
        let settings = SessionConfig::default().to_settings();

        assert!(matches!(
            settings.video.transcoding_view_resolution,
            FrameSize::Scale(scale) if (scale - huawei_profile::HUAWEI_VIEW_RESOLUTION_SCALE).abs() < f32::EPSILON
        ));
        assert!(matches!(
            settings.video.emulated_headset_view_resolution,
            FrameSize::Scale(scale) if (scale - huawei_profile::HUAWEI_VIEW_RESOLUTION_SCALE).abs() < f32::EPSILON
        ));
        assert_eq!(
            settings.video.preferred_fps,
            huawei_profile::HUAWEI_PREFERRED_FPS
        );
        assert_eq!(settings.video.preferred_codec, CodecType::H264);
        assert!(matches!(
            settings.video.bitrate.mode,
            BitrateMode::ConstantMbps(mbps) if mbps == huawei_profile::HUAWEI_BITRATE_CONSTANT_MBPS
        ));
        assert!(matches!(
            settings.video.foveated_encoding,
            settings_schema::Switch::Enabled(ref config)
                if config.center_size == huawei_profile::HUAWEI_FOVEATED_CENTER_SIZE
                    && config.center_shift == huawei_profile::HUAWEI_FOVEATED_CENTER_SHIFT
                    && config.edge_ratio == huawei_profile::HUAWEI_FOVEATED_EDGE_RATIO
        ));
        assert_eq!(
            settings.video.max_buffering_frames,
            huawei_profile::HUAWEI_MAX_BUFFERING_FRAMES
        );
        assert!(!settings.connection.preferred_stream_transports.any_udp());
        assert_eq!(
            settings.connection.max_queued_server_video_frames,
            huawei_profile::HUAWEI_MAX_QUEUED_SERVER_VIDEO_FRAMES
        );
        assert!(settings.connection.client_discovery.as_option().is_none());
    }

    #[test]
    fn test_merge_from_json_upgrades_existing_saved_session() {
        let saved_json = json::json!({
            "server_version": "20.11.0",
            "session_settings": {
                "video": {
                    "preferred_fps": 60.0,
                    "bitrate": {
                        "mode": {
                            "variant": "ConstantMbps",
                            "ConstantMbps": 20
                        }
                    }
                }
            }
        });

        let mut session = SessionConfig::default();
        session.merge_from_json(&saved_json).unwrap();

        let settings = session.to_settings();
        assert_eq!(settings.video.preferred_fps, 60.0);
        assert!(matches!(
            settings.video.bitrate.mode,
            BitrateMode::ConstantMbps(20)
        ));
        assert!(!settings.connection.preferred_stream_transports.any_udp());
        assert_eq!(
            settings.connection.max_queued_server_video_frames,
            huawei_profile::HUAWEI_MAX_QUEUED_SERVER_VIDEO_FRAMES
        );
        assert!(settings.connection.client_discovery.as_option().is_none());
        assert!(is_valid_pairing_pin(&session.pairing_pin));
    }

    #[test]
    fn test_legacy_session_with_intel_async_depth_loads_cleanly() {
        // Direct deserialization path (full session.json with legacy async_depth field)
        let mut value = json::to_value(SessionConfig::default()).unwrap();
        value
            .pointer_mut("/session_settings/video/encoder_config/intel")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("async_depth".into(), json::json!(4));

        let parsed: SessionConfig = json::from_value(value.clone()).unwrap();
        let _settings = parsed.to_settings();

        // merge_from_json fast path
        let mut merged = SessionConfig::default();
        merged.merge_from_json(&value).unwrap();
        let _settings = merged.to_settings();

        // merge_from_json extrapolation path (partial legacy JSON)
        let partial_legacy = json::json!({
            "session_settings": {
                "video": {
                    "encoder_config": {
                        "intel": {
                            "low_power_mode": false,
                            "async_depth": 4,
                            "enable_intra_refresh": true,
                            "intra_refresh_cycle_size": 32
                        }
                    }
                }
            }
        });
        let mut extrapolated = SessionConfig::default();
        extrapolated.merge_from_json(&partial_legacy).unwrap();
        let settings = extrapolated.to_settings();
        assert!(!settings.video.encoder_config.intel.low_power_mode);
        assert!(settings.video.encoder_config.intel.enable_intra_refresh);
        assert_eq!(
            settings.video.encoder_config.intel.intra_refresh_cycle_size,
            32
        );
    }
}

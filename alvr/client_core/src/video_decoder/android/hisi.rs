use alvr_session::{CodecType, MediacodecPropType, MediacodecProperty};
use std::time::Duration;

pub const AVC_DECODER_NAME: &str = "OMX.hisi.video.decoder.avc";
pub const HEVC_DECODER_NAME: &str = "OMX.hisi.video.decoder.hevc";
pub const INPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(5);
pub const OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(20);
pub const MAX_BOUNDED_OPERATING_RATE: i32 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionDecision {
    Apply,
    Skip(&'static str),
}

pub fn decoder_name_for_codec(codec: CodecType) -> Option<&'static str> {
    match codec {
        CodecType::H264 => Some(AVC_DECODER_NAME),
        CodecType::Hevc => Some(HEVC_DECODER_NAME),
        CodecType::AV1 => None,
    }
}

pub fn supports_codec(codec: CodecType) -> bool {
    decoder_name_for_codec(codec).is_some()
}

pub fn filter_mediacodec_option(key: &str, prop: &MediacodecProperty) -> OptionDecision {
    if key.starts_with("vendor.qti-") {
        return OptionDecision::Skip("Qualcomm vendor key");
    }

    match key {
        "priority" => OptionDecision::Apply,
        "operating-rate" => {
            let is_bounded = match prop.ty {
                MediacodecPropType::Int32 => prop
                    .value
                    .parse::<i32>()
                    .is_ok_and(|rate| (1..=MAX_BOUNDED_OPERATING_RATE).contains(&rate)),
                MediacodecPropType::Int64 => prop
                    .value
                    .parse::<i64>()
                    .is_ok_and(|rate| (1..=i64::from(MAX_BOUNDED_OPERATING_RATE)).contains(&rate)),
                MediacodecPropType::Float => prop.value.parse::<f32>().is_ok_and(|rate| {
                    rate.is_finite() && rate > 0.0 && rate <= MAX_BOUNDED_OPERATING_RATE as f32
                }),
                MediacodecPropType::String => false,
            };

            if is_bounded {
                OptionDecision::Apply
            } else {
                OptionDecision::Skip("unbounded or invalid operating-rate")
            }
        }
        _ => OptionDecision::Skip("not in HiSilicon allowlist"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int32_prop(value: i32) -> MediacodecProperty {
        MediacodecProperty {
            ty: MediacodecPropType::Int32,
            value: value.to_string(),
        }
    }

    #[test]
    fn maps_supported_codecs_to_hisilicon_decoders() {
        assert_eq!(
            decoder_name_for_codec(CodecType::H264),
            Some(AVC_DECODER_NAME)
        );
        assert_eq!(
            decoder_name_for_codec(CodecType::Hevc),
            Some(HEVC_DECODER_NAME)
        );
        assert_eq!(decoder_name_for_codec(CodecType::AV1), None);

        assert!(supports_codec(CodecType::H264));
        assert!(supports_codec(CodecType::Hevc));
        assert!(!supports_codec(CodecType::AV1));
    }

    #[test]
    fn filters_default_mediacodec_options_for_hisilicon() {
        assert_eq!(
            filter_mediacodec_option("priority", &int32_prop(0)),
            OptionDecision::Apply
        );
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("vendor.qti-ext-dec-low-latency.enable", &int32_prop(1)),
            OptionDecision::Skip(_)
        ));
    }

    #[test]
    fn allows_bounded_operating_rate_and_rejects_unbounded_or_unknown_keys() {
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(70)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option(
                "operating-rate",
                &MediacodecProperty {
                    ty: MediacodecPropType::Float,
                    value: "120.0".into(),
                }
            ),
            OptionDecision::Apply
        );
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(0)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(-1)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option(
                "operating-rate",
                &int32_prop(MAX_BOUNDED_OPERATING_RATE + 1)
            ),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("low-latency", &int32_prop(1)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("vendor.qti-ext-dec-picture-order.enable", &int32_prop(1)),
            OptionDecision::Skip(_)
        ));
    }
}

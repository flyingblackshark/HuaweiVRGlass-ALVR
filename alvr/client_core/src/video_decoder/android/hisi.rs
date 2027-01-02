#[cfg(target_os = "android")]
use alvr_common::anyhow::{Context, Result, anyhow};
use alvr_common::{parking_lot::Mutex, warn};
use alvr_session::{CodecType, MediacodecPropType, MediacodecProperty};
#[cfg(target_os = "android")]
use ndk::media::{
    image_reader::ImageReader,
    media_codec::{MediaCodec, MediaCodecDirection, MediaFormat},
};
use std::{collections::VecDeque, sync::Arc, time::Duration};

pub const AVC_DECODER_NAME: &str = "OMX.hisi.video.decoder.avc";
pub const HEVC_DECODER_NAME: &str = "OMX.hisi.video.decoder.hevc";
pub const INPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(15);
pub const OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(20);
// Kirin 980's OMX.hisi.video.decoder.avc caps output port nBufferCountActual at 13 for
// 3072x1536 H.264 streams (10 DPB + 3 undequeued). Setting max_images >= 4 forces ACodec to
// request 14..17 buffers on output port reconfiguration and fail with ERROR_UNSUPPORTED (-1010).
pub const IMAGE_READER_MAX_IMAGES: usize = 3;
pub const MAX_BOUNDED_OPERATING_RATE: i32 = 240;
pub const DEFAULT_BOUNDED_OPERATING_RATE: i32 = 120;
pub const OPERATING_RATE_HEADROOM_FACTOR: f32 = 1.5;

#[derive(Debug, Clone, PartialEq)]
pub enum OptionDecision {
    Apply,
    Clamp(MediacodecProperty),
    Skip(&'static str),
}

pub fn output_error_backoff(error_counter: u32) -> Duration {
    match error_counter {
        0 | 1 => Duration::from_millis(2),
        2 => Duration::from_millis(5),
        _ => Duration::from_millis(10),
    }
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

pub fn bounded_operating_rate(refresh_rate_hint: Option<f32>) -> i32 {
    match refresh_rate_hint {
        Some(hz) if hz.is_finite() && hz > 0.0 => {
            let scaled = (hz * OPERATING_RATE_HEADROOM_FACTOR).ceil();
            if !scaled.is_finite() || scaled >= MAX_BOUNDED_OPERATING_RATE as f32 {
                MAX_BOUNDED_OPERATING_RATE
            } else {
                (scaled as i32).clamp(1, MAX_BOUNDED_OPERATING_RATE)
            }
        }
        _ => DEFAULT_BOUNDED_OPERATING_RATE,
    }
}

pub fn configured_frame_rate(refresh_rate_hint: Option<f32>) -> Option<i32> {
    match refresh_rate_hint {
        Some(hz) if hz.is_finite() && hz > 0.0 => {
            let rounded = hz.round();
            if !rounded.is_finite() || rounded < 1.0 {
                None
            } else if rounded >= MAX_BOUNDED_OPERATING_RATE as f32 {
                Some(MAX_BOUNDED_OPERATING_RATE)
            } else {
                Some(rounded as i32)
            }
        }
        _ => None,
    }
}

pub fn filter_mediacodec_option(
    key: &str,
    prop: &MediacodecProperty,
    refresh_rate_hint: Option<f32>,
) -> OptionDecision {
    if key.starts_with("vendor.qti-") {
        return OptionDecision::Skip("Qualcomm vendor key");
    }

    match key {
        "priority" => OptionDecision::Apply,
        "operating-rate" => {
            let max_rate = bounded_operating_rate(refresh_rate_hint);
            match prop.ty {
                MediacodecPropType::Int32 => match prop.value.parse::<i32>() {
                    Ok(rate) if (1..=max_rate).contains(&rate) => OptionDecision::Apply,
                    Ok(rate) if rate > max_rate => OptionDecision::Clamp(MediacodecProperty {
                        ty: MediacodecPropType::Int32,
                        value: max_rate.to_string(),
                    }),
                    _ => OptionDecision::Skip("invalid operating-rate"),
                },
                MediacodecPropType::Int64 => match prop.value.parse::<i64>() {
                    Ok(rate) if (1..=i64::from(max_rate)).contains(&rate) => OptionDecision::Apply,
                    Ok(rate) if rate > i64::from(max_rate) => {
                        OptionDecision::Clamp(MediacodecProperty {
                            ty: MediacodecPropType::Int64,
                            value: max_rate.to_string(),
                        })
                    }
                    _ => OptionDecision::Skip("invalid operating-rate"),
                },
                MediacodecPropType::Float => match prop.value.parse::<f32>() {
                    Ok(rate) if rate.is_finite() && rate > 0.0 && rate <= max_rate as f32 => {
                        OptionDecision::Apply
                    }
                    Ok(rate) if rate.is_finite() && rate > max_rate as f32 => {
                        OptionDecision::Clamp(MediacodecProperty {
                            ty: MediacodecPropType::Float,
                            value: max_rate.to_string(),
                        })
                    }
                    _ => OptionDecision::Skip("invalid operating-rate"),
                },
                MediacodecPropType::String => OptionDecision::Skip("invalid operating-rate"),
            }
        }
        _ => OptionDecision::Skip("not in HiSilicon allowlist"),
    }
}

#[derive(Clone, Copy)]
pub struct HuaweiDecoderProfile {
    pub enabled: bool,
    pub use_hisi_decoder: bool,
}

impl HuaweiDecoderProfile {
    pub fn detect(codec: CodecType, force_software_decoder: bool) -> Self {
        let enabled = alvr_system_info::platform(None, None).is_huawei();
        Self {
            enabled,
            use_hisi_decoder: enabled && supports_codec(codec) && !force_software_decoder,
        }
    }

    pub fn image_reader_max_images(&self, default_max: usize) -> usize {
        if self.use_hisi_decoder {
            IMAGE_READER_MAX_IMAGES
        } else {
            default_max
        }
    }

    pub fn queue_capacity(&self, default_capacity: usize) -> usize {
        if self.use_hisi_decoder {
            // Leave one slot for the retained frame and one free slot for the next acquired image.
            IMAGE_READER_MAX_IMAGES.saturating_sub(2).max(1)
        } else {
            default_capacity
        }
    }

    pub fn input_dequeue_timeout(&self) -> Duration {
        if self.use_hisi_decoder {
            INPUT_DEQUEUE_TIMEOUT
        } else {
            Duration::ZERO
        }
    }

    pub fn dequeue_timeout(&self) -> Duration {
        if self.use_hisi_decoder {
            OUTPUT_DEQUEUE_TIMEOUT
        } else {
            Duration::from_millis(1)
        }
    }
}

#[cfg(target_os = "android")]
pub fn create_hisi_decoder(
    codec: CodecType,
    format: &MediaFormat,
    image_reader: &ImageReader,
) -> Result<MediaCodec> {
    let codec_name = decoder_name_for_codec(codec)
        .ok_or_else(|| anyhow!("no HiSilicon hardware decoder for codec: {codec:?}"))?;
    let decoder = MediaCodec::from_codec_name(codec_name)
        .ok_or_else(|| anyhow!("no such codec: {codec_name}"))?;

    decoder
        .configure(
            format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| format!("failed to configure {codec_name}"))?;

    decoder
        .start()
        .with_context(|| format!("failed to start {codec_name}"))?;

    Ok(decoder)
}

/// Tracks original ALVR nanosecond timestamps when releasing MediaCodec output buffers with
/// `release_output_buffer(buffer, true)`.
///
/// MediaCodec converts its microsecond PTS to the Surface's nanosecond timestamp (multiplying by
/// 1000). Because ALVR stores nanoseconds in the PTS field, we reverse-match
/// `surface_timestamp / 1000` against the queued ALVR timestamps to preserve exact reprojection.
#[derive(Clone, Default)]
pub struct ImmediateTimestampTracker {
    queued: Arc<Mutex<VecDeque<Duration>>>,
}

impl ImmediateTimestampTracker {
    pub fn push(&self, presentation_time_ns: i64) {
        self.queued
            .lock()
            .push_back(Duration::from_nanos(presentation_time_ns as u64));
    }

    pub fn rollback_last(&self) {
        self.queued.lock().pop_back();
    }

    pub fn resolve(&self, surface_timestamp: Duration) -> Duration {
        let recovered = Duration::from_nanos(surface_timestamp.as_nanos() as u64 / 1000);
        let mut timestamps = self.queued.lock();

        if let Some(index) = timestamps.iter().position(|ts| *ts == recovered) {
            if index > 0 {
                warn!("Immediate decoder timestamp resynchronized after {index} skipped frame(s)");
            }
            timestamps.drain(..=index);
            return recovered;
        }

        let mut skipped = 0;
        while timestamps.front().is_some_and(|ts| *ts < recovered) {
            timestamps.pop_front();
            skipped += 1;
        }
        if skipped > 0 {
            warn!("Immediate decoder timestamp dropped {skipped} stale queued frame(s)");
        }

        timestamps.pop_front().unwrap_or(surface_timestamp)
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

    fn int64_prop(value: i64) -> MediacodecProperty {
        MediacodecProperty {
            ty: MediacodecPropType::Int64,
            value: value.to_string(),
        }
    }

    fn float_prop(value: &str) -> MediacodecProperty {
        MediacodecProperty {
            ty: MediacodecPropType::Float,
            value: value.to_string(),
        }
    }

    fn string_prop(value: &str) -> MediacodecProperty {
        MediacodecProperty {
            ty: MediacodecPropType::String,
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
    fn computes_bounded_operating_rate_and_frame_rate_from_refresh_rate() {
        assert_eq!(bounded_operating_rate(Some(70.0)), 105);
        assert_eq!(bounded_operating_rate(Some(90.0)), 135);
        assert_eq!(bounded_operating_rate(Some(120.0)), 180);
        assert_eq!(bounded_operating_rate(Some(160.0)), 240);
        assert_eq!(
            bounded_operating_rate(Some(200.0)),
            MAX_BOUNDED_OPERATING_RATE
        );
        assert_eq!(
            bounded_operating_rate(Some(f32::MAX)),
            MAX_BOUNDED_OPERATING_RATE
        );
        assert_eq!(bounded_operating_rate(None), DEFAULT_BOUNDED_OPERATING_RATE);
        for invalid in [0.0, -70.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                bounded_operating_rate(Some(invalid)),
                DEFAULT_BOUNDED_OPERATING_RATE,
                "expected invalid refresh rate {invalid} to fall back to default"
            );
            assert_eq!(
                configured_frame_rate(Some(invalid)),
                None,
                "expected invalid refresh rate {invalid} to produce no frame-rate"
            );
        }

        assert_eq!(configured_frame_rate(Some(70.0)), Some(70));
        assert_eq!(configured_frame_rate(Some(69.6)), Some(70));
        assert_eq!(configured_frame_rate(Some(90.0)), Some(90));
        assert_eq!(configured_frame_rate(Some(0.4)), None);
        assert_eq!(configured_frame_rate(None), None);
        assert_eq!(
            configured_frame_rate(Some(300.0)),
            Some(MAX_BOUNDED_OPERATING_RATE)
        );
    }

    #[test]
    fn filters_mediacodec_options_for_hisilicon() {
        assert_eq!(
            filter_mediacodec_option("priority", &int32_prop(0), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(70), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(85), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX), Some(70.0)),
            OptionDecision::Clamp(int32_prop(105))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX), Some(90.0)),
            OptionDecision::Clamp(int32_prop(135))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX), None),
            OptionDecision::Clamp(int32_prop(DEFAULT_BOUNDED_OPERATING_RATE))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX), Some(200.0)),
            OptionDecision::Clamp(int32_prop(MAX_BOUNDED_OPERATING_RATE))
        );
        assert!(matches!(
            filter_mediacodec_option(
                "vendor.qti-ext-dec-low-latency.enable",
                &int32_prop(1),
                Some(70.0)
            ),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("frame-rate", &int32_prop(70), Some(70.0)),
            OptionDecision::Skip(_)
        ));
    }

    #[test]
    fn clamps_and_validates_operating_rate_options() {
        // 70 Hz stream -> ceiling is 105 fps.
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(1), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(105), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(106), Some(70.0)),
            OptionDecision::Clamp(int32_prop(105))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MAX), Some(70.0)),
            OptionDecision::Clamp(int32_prop(105))
        );
        // High refresh rate (200 Hz) still caps at MAX_BOUNDED_OPERATING_RATE (240).
        assert_eq!(
            filter_mediacodec_option(
                "operating-rate",
                &int32_prop(MAX_BOUNDED_OPERATING_RATE),
                Some(200.0)
            ),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option(
                "operating-rate",
                &int32_prop(MAX_BOUNDED_OPERATING_RATE + 1),
                Some(200.0)
            ),
            OptionDecision::Clamp(int32_prop(MAX_BOUNDED_OPERATING_RATE))
        );
        // Non-finite refresh rate falls back to 120 fps ceiling.
        for invalid_hz in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -70.0] {
            assert_eq!(
                filter_mediacodec_option("operating-rate", &int32_prop(120), Some(invalid_hz)),
                OptionDecision::Apply
            );
            assert_eq!(
                filter_mediacodec_option("operating-rate", &int32_prop(121), Some(invalid_hz)),
                OptionDecision::Clamp(int32_prop(DEFAULT_BOUNDED_OPERATING_RATE))
            );
        }
        // <= 0 or unparseable Int32 skips.
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(0), Some(70.0)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(-1), Some(70.0)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int32_prop(i32::MIN), Some(70.0)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option(
                "operating-rate",
                &MediacodecProperty {
                    ty: MediacodecPropType::Int32,
                    value: "not-a-number".to_string(),
                },
                Some(70.0)
            ),
            OptionDecision::Skip(_)
        ));

        // Int64: positive <= ceiling applies, > ceiling clamps, <= 0 skips.
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int64_prop(105), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int64_prop(120), Some(70.0)),
            OptionDecision::Clamp(int64_prop(105))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int64_prop(120), None),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int64_prop(i64::MAX), Some(90.0)),
            OptionDecision::Clamp(int64_prop(135))
        );
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int64_prop(0), Some(70.0)),
            OptionDecision::Skip(_)
        ));
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &int64_prop(-10), Some(70.0)),
            OptionDecision::Skip(_)
        ));

        // Float: finite positive <= ceiling applies, finite > ceiling clamps, non-positive or non-finite skips.
        assert_eq!(
            filter_mediacodec_option("operating-rate", &float_prop("105.0"), Some(70.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &float_prop("105.5"), Some(70.0)),
            OptionDecision::Clamp(float_prop("105"))
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &float_prop("240.0"), Some(200.0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &float_prop("300.5"), Some(200.0)),
            OptionDecision::Clamp(float_prop(&MAX_BOUNDED_OPERATING_RATE.to_string()))
        );
        for invalid in ["0.0", "-1.0", "NaN", "inf", "-inf", "abc"] {
            assert!(
                matches!(
                    filter_mediacodec_option("operating-rate", &float_prop(invalid), Some(70.0)),
                    OptionDecision::Skip(_)
                ),
                "expected float operating-rate {invalid} to be skipped"
            );
        }

        // String is always skipped.
        assert!(matches!(
            filter_mediacodec_option("operating-rate", &string_prop("105"), Some(70.0)),
            OptionDecision::Skip(_)
        ));
    }

    #[test]
    fn huawei_queue_capacity_preserves_image_reader_slot_invariants() {
        let huawei = HuaweiDecoderProfile {
            enabled: true,
            use_hisi_decoder: true,
        };
        let max_images = huawei.image_reader_max_images(10);
        let capacity = huawei.queue_capacity(10);

        assert_eq!(max_images, IMAGE_READER_MAX_IMAGES);
        assert_eq!(max_images, 3);
        assert_eq!(capacity, 1);
        // 1 slot pinned by `retained_frame` + 1 free slot for `acquire_next_image`.
        assert!(capacity + 2 <= max_images);
        assert_eq!(huawei.input_dequeue_timeout(), Duration::from_millis(15));

        let huawei_sw = HuaweiDecoderProfile {
            enabled: true,
            use_hisi_decoder: false,
        };
        assert_eq!(huawei_sw.image_reader_max_images(10), 10);
        assert_eq!(huawei_sw.queue_capacity(4), 4);
        assert_eq!(huawei_sw.input_dequeue_timeout(), Duration::ZERO);

        let non_huawei = HuaweiDecoderProfile {
            enabled: false,
            use_hisi_decoder: false,
        };
        assert_eq!(non_huawei.image_reader_max_images(10), 10);
        assert_eq!(non_huawei.queue_capacity(4), 4);
        assert_eq!(non_huawei.input_dequeue_timeout(), Duration::ZERO);
    }

    #[test]
    fn caps_output_error_backoff_durations() {
        assert_eq!(output_error_backoff(1), Duration::from_millis(2));
        assert_eq!(output_error_backoff(2), Duration::from_millis(5));
        assert_eq!(output_error_backoff(3), Duration::from_millis(10));
        assert_eq!(output_error_backoff(4), Duration::from_millis(10));
        assert_eq!(output_error_backoff(10), Duration::from_millis(10));
        assert_eq!(output_error_backoff(u32::MAX), Duration::from_millis(10));
    }
}

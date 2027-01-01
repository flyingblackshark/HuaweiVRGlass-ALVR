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
pub const INPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(5);
pub const OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(20);
// Kirin 980's OMX.hisi.video.decoder.avc caps output port nBufferCountActual at 13 for
// 3072x1536 H.264 streams (10 DPB + 3 undequeued). Setting max_images >= 4 forces ACodec to
// request 14..17 buffers on output port reconfiguration and fail with ERROR_UNSUPPORTED (-1010).
pub const IMAGE_READER_MAX_IMAGES: usize = 3;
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
    fn filters_mediacodec_options_for_hisilicon() {
        assert_eq!(
            filter_mediacodec_option("priority", &int32_prop(0)),
            OptionDecision::Apply
        );
        assert_eq!(
            filter_mediacodec_option("operating-rate", &int32_prop(70)),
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
}

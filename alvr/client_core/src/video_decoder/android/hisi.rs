use alvr_common::{
    anyhow::{Context, Result, anyhow},
    parking_lot::Mutex,
    warn,
};
use alvr_session::CodecType;
use ndk::media::{
    image_reader::ImageReader,
    media_codec::{MediaCodec, MediaCodecDirection, MediaFormat},
};
use std::{collections::VecDeque, sync::Arc, time::Duration};

pub const AVC_DECODER_NAME: &str = "OMX.hisi.video.decoder.avc";
pub const OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(20);
pub const IMAGE_READER_MAX_IMAGES: usize = 4;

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
            use_hisi_decoder: enabled && codec == CodecType::H264 && !force_software_decoder,
        }
    }

    pub fn image_reader_max_images(&self, default_max: usize) -> usize {
        if self.enabled {
            IMAGE_READER_MAX_IMAGES
        } else {
            default_max
        }
    }

    pub fn queue_capacity(&self, default_capacity: usize) -> usize {
        if self.enabled {
            // acquire_latest_image needs at least two unacquired slots to discard stale frames.
            IMAGE_READER_MAX_IMAGES.saturating_sub(2).max(1)
        } else {
            default_capacity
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

pub fn create_hisi_decoder(format: &MediaFormat, image_reader: &ImageReader) -> Result<MediaCodec> {
    let decoder = MediaCodec::from_codec_name(AVC_DECODER_NAME)
        .ok_or_else(|| anyhow!("no such codec: {AVC_DECODER_NAME}"))?;

    decoder
        .configure(
            format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| format!("failed to configure {AVC_DECODER_NAME}"))?;

    decoder
        .start()
        .with_context(|| format!("failed to start {AVC_DECODER_NAME}"))?;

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
            recovered
        } else {
            timestamps.pop_front().unwrap_or(surface_timestamp)
        }
    }
}

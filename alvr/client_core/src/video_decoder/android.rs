use super::{
    DEFAULT_OUTPUT_DEQUEUE_TIMEOUT, DEQUEUE_THREAD_NAME, DEQUEUE_THREAD_PRIORITY, DecodedFrame,
    DecoderCleanupGuard, DecoderStartupNotifier, ImageAcquireOutcome, QueuedFrame,
    SOFTWARE_FALLBACK_IMAGE_READER_MAX_IMAGES, StartupFailureGuard, VideoDecoderConfig,
    dequeue_frame_from_queue, handle_image_available, hisi, stop_decoder_source,
};
use alvr_common::{
    RelaxedAtomic, ToAny,
    anyhow::{Context, Result, anyhow, bail},
    error, info,
    parking_lot::{Condvar, Mutex},
    warn,
};
use alvr_session::{CodecType, MediacodecPropType, MediacodecProperty};
use ndk::{
    hardware_buffer::HardwareBufferUsage,
    media::{
        image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
        media_codec::{
            DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec,
            MediaCodecDirection, MediaFormat,
        },
    },
};
use std::{
    collections::VecDeque,
    mem,
    ops::Deref,
    ptr,
    sync::{Arc, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct FakeThreadSafe<T>(T);
unsafe impl<T> Send for FakeThreadSafe<T> {}
unsafe impl<T> Sync for FakeThreadSafe<T> {}

impl<T> Deref for FakeThreadSafe<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

type SharedMediaCodec = Arc<FakeThreadSafe<MediaCodec>>;

pub struct VideoDecoderSink {
    inner: Arc<Mutex<Option<SharedMediaCodec>>>,
    input_dequeue_timeout: Duration,
}

unsafe impl Send for VideoDecoderSink {}

impl VideoDecoderSink {
    // Block until the buffer has been written or timeout is reached. Returns false if timeout.
    pub fn push_frame_nal(&mut self, timestamp: Duration, data: &[u8]) -> Result<bool> {
        let Some(decoder) = &*self.inner.lock() else {
            // This might happen only during destruction
            return Ok(false);
        };

        match decoder.dequeue_input_buffer(self.input_dequeue_timeout) {
            Ok(DequeuedInputBufferResult::Buffer(mut buffer)) => {
                let buffer_capacity = buffer.buffer_mut().len();
                if data.len() > buffer_capacity {
                    bail!(
                        "NAL unit length {} exceeds MediaCodec input buffer capacity {}",
                        data.len(),
                        buffer_capacity
                    );
                }

                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        buffer.buffer_mut().as_mut_ptr().cast(),
                        data.len(),
                    )
                };

                // NB: the function expects the timestamp in micros, but nanos is used to have
                // complete precision, so when converted back to Duration it can compare correctly
                // to other Durations
                decoder.queue_input_buffer(buffer, 0, data.len(), timestamp.as_nanos() as _, 0)?;

                Ok(true)
            }
            Ok(DequeuedInputBufferResult::TryAgainLater) => Ok(false),
            Err(e) => bail!("{e}"),
        }
    }
}

type QueuedImage = QueuedFrame<FakeThreadSafe<Image>>;

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    running: Arc<RelaxedAtomic>,
    dequeue_thread: Option<JoinHandle<Option<FakeThreadSafe<ImageReader>>>>,
    image_queue: Arc<Mutex<VecDeque<QueuedImage>>>,
    frame_available_notifier: Arc<Condvar>,
    config: VideoDecoderConfig,
    buffering_running_average: f32,
    huawei_profile: hisi::HuaweiDecoderProfile,
    retained_frame: Option<QueuedImage>,
    logged_retained_frame_reuse: bool,
}

unsafe impl Send for VideoDecoderSource {}

impl VideoDecoderSource {
    fn dequeue_frame_inner(&mut self, deadline: Option<Instant>) -> Option<DecodedFrame> {
        dequeue_frame_from_queue(
            &self.image_queue,
            &self.frame_available_notifier,
            &self.running,
            &self.config,
            self.huawei_profile.enabled,
            &mut self.buffering_running_average,
            &mut self.retained_frame,
            &mut self.logged_retained_frame_reuse,
            deadline,
            |image| image.hardware_buffer().unwrap().as_ptr().cast(),
        )
        .map(|(timestamp, buffer_ptr, is_reused)| DecodedFrame {
            timestamp,
            buffer_ptr,
            is_reused,
        })
    }

    // The application MUST finish using the returned buffer before calling this function again
    pub fn dequeue_frame(&mut self) -> Option<DecodedFrame> {
        self.dequeue_frame_inner(None)
    }

    // Wait on a condvar until a fresh frame arrives or `deadline` expires.
    pub fn dequeue_frame_until(&mut self, deadline: Instant) -> Option<DecodedFrame> {
        self.dequeue_frame_inner(Some(deadline))
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        stop_decoder_source(
            &self.image_queue,
            &mut self.retained_frame,
            &self.running,
            &self.frame_available_notifier,
            &mut self.dequeue_thread,
        );
    }
}

fn mime_for_codec(codec: CodecType) -> &'static str {
    match codec {
        CodecType::H264 => "video/avc",
        CodecType::Hevc => "video/hevc",
        CodecType::AV1 => "video/av01",
    }
}

fn apply_mediacodec_option(
    format: &mut MediaFormat,
    key: &str,
    prop: &MediacodecProperty,
) -> Result<()> {
    match prop.ty {
        MediacodecPropType::Float => prop
            .value
            .parse()
            .map(|value| format.set_f32(key, value))
            .to_any(),
        MediacodecPropType::Int32 => prop
            .value
            .parse()
            .map(|value| format.set_i32(key, value))
            .to_any(),
        MediacodecPropType::Int64 => prop
            .value
            .parse()
            .map(|value| format.set_i64(key, value))
            .to_any(),
        MediacodecPropType::String => Ok(format.set_str(key, &prop.value)),
    }
}

fn create_image_reader(max_images: usize) -> Result<ImageReader> {
    ImageReader::new_with_usage(
        1,
        1,
        ImageFormat::PRIVATE,
        HardwareBufferUsage::GPU_SAMPLED_IMAGE,
        max_images as i32,
    )
    .map_err(|e| anyhow!("{e}"))
}

// Attempts to create a MediaCodec, and then configure and start it.
fn decoder_setup(
    codec_type: CodecType,
    is_software: bool,
    format: &MediaFormat,
    image_reader: &ImageReader,
) -> Result<MediaCodec> {
    let decoder = if is_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
        };
        MediaCodec::from_codec_name(sw_codec_name)
            .ok_or_else(|| anyhow!("no such codec: {sw_codec_name}"))?
    } else {
        let mime = mime_for_codec(codec_type);
        MediaCodec::from_decoder_type(mime)
            .ok_or_else(|| anyhow!("unable to find decoder for mime type: {mime}"))?
    };
    decoder
        .configure(
            format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| "failed to configure decoder")?;

    decoder
        .start()
        .with_context(|| "failed to start decoder")?;

    Ok(decoder)
}

// Use a Weak reference in the ImageReader callback to avoid keeping ClientCoreContext alive.
#[allow(clippy::too_many_arguments)]
fn decoder_lifecycle(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: Weak<impl Fn(Result<Duration>) + Send + Sync + 'static>,
    running: Arc<RelaxedAtomic>,
    decoder_sink: Arc<Mutex<Option<SharedMediaCodec>>>,
    startup_notifier: Arc<DecoderStartupNotifier>,
    image_queue: Arc<Mutex<VecDeque<QueuedImage>>>,
    frame_available_notifier: Arc<Condvar>,
    image_reader: &mut ImageReader,
) -> Result<()> {
    let huawei_profile =
        hisi::HuaweiDecoderProfile::detect(config.codec, config.force_software_decoder);
    let mime = mime_for_codec(config.codec);

    let mut format = MediaFormat::new();
    format.set_str("mime", mime);
    if let Some((width, height)) = config.configured_frame_size {
        let width = width as i32;
        let height = height as i32;
        // Huawei's Android 10 MediaCodec fails or stalls while reconnecting its output Surface
        // when the dummy 512x1024 format resizes to the real stereo stream dimensions.
        format.set_i32("width", width);
        format.set_i32("height", height);
        format.set_i32("max-width", width);
        format.set_i32("max-height", height);
    } else {
        // Given https://github.com/alvr-org/ALVR/pull/1933#discussion_r1431902906 - change at own risk.
        // It might be harmless, it might not be, but it's definitely a risk.
        format.set_i32("width", 512);
        format.set_i32("height", 1024);
    }
    format.set_buffer("csd-0", &csd_0);

    if huawei_profile.use_hisi_decoder {
        if let Some(frame_rate) = hisi::configured_frame_rate(config.refresh_rate_hint) {
            format.set_i32("frame-rate", frame_rate);
            info!("[HVR-HISI] Set MediaCodec frame-rate = {frame_rate}");
        }
        for (key, prop) in &config.options {
            match hisi::filter_mediacodec_option(key, prop, config.refresh_rate_hint) {
                hisi::OptionDecision::Apply => {
                    if let Err(e) = apply_mediacodec_option(&mut format, key, prop) {
                        error!("Failed to set property {key} to {}: {e}", prop.value);
                    }
                }
                hisi::OptionDecision::Clamp(clamped_prop) => {
                    info!(
                        "[HVR-HISI] Clamped MediaCodec option {key} = {} -> {}",
                        prop.value, clamped_prop.value
                    );
                    if let Err(e) = apply_mediacodec_option(&mut format, key, &clamped_prop) {
                        error!(
                            "Failed to set property {key} to {}: {e}",
                            clamped_prop.value
                        );
                    }
                }
                hisi::OptionDecision::Skip(reason) => {
                    info!(
                        "[HVR-HISI] Skipped MediaCodec option {key} = {} ({reason})",
                        prop.value
                    );
                }
            }
        }
    } else {
        for (key, prop) in &config.options {
            if let Err(e) = apply_mediacodec_option(&mut format, key, prop) {
                error!("Failed to set property {key} to {}: {e}", prop.value);
            }
        }
    }

    info!("Using AMediaCodec format:{} ", format);

    let (decoder, used_software_fallback) = if config.force_software_decoder {
        (decoder_setup(config.codec, true, &format, image_reader)?, true)
    } else if huawei_profile.use_hisi_decoder {
        match hisi::create_hisi_decoder(config.codec, &format, image_reader) {
            Ok(d) => (d, false),
            Err(e) => {
                error!("Attempting software fallback after HiSilicon decoder failed: {e:#}");
                let fallback_reader = create_image_reader(SOFTWARE_FALLBACK_IMAGE_READER_MAX_IMAGES)
                    .context("Failed to create software fallback ImageReader")?;
                let previous_reader = mem::replace(image_reader, fallback_reader);
                drop(previous_reader);

                (decoder_setup(config.codec, true, &format, image_reader)?, true)
            }
        }
    } else {
        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match decoder_setup(config.codec, false, &format, image_reader) {
            Ok(d) => (d, false),
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");

                (decoder_setup(config.codec, true, &format, image_reader)?, true)
            }
        }
    };

    let decoder_guard = DecoderCleanupGuard::new(
        Arc::clone(&decoder_sink),
        FakeThreadSafe(decoder),
        |decoder| {
            if let Err(e) = decoder.stop() {
                error!("Failed to stop MediaCodec: {e}");
            }
        },
    );

    let render_immediately = huawei_profile.enabled && !used_software_fallback;
    let output_dequeue_timeout = if used_software_fallback {
        DEFAULT_OUTPUT_DEQUEUE_TIMEOUT
    } else {
        huawei_profile.dequeue_timeout()
    };
    let available_buffering_frames = if used_software_fallback {
        (2. * config.max_buffering_frames).ceil() as usize
    } else {
        huawei_profile.queue_capacity((2. * config.max_buffering_frames).ceil() as usize)
    };
    let immediate_timestamps = hisi::ImmediateTimestampTracker::default();

    image_reader.set_image_listener(Box::new({
        let running = Arc::clone(&running);
        let image_queue = Arc::clone(&image_queue);
        let frame_available_notifier = Arc::clone(&frame_available_notifier);
        let immediate_timestamps = immediate_timestamps.clone();
        move |image_reader| {
            handle_image_available(
                &running,
                &image_queue,
                &frame_available_notifier,
                available_buffering_frames,
                || match image_reader.acquire_next_image() {
                    Ok(AcquireResult::Image(image)) => {
                        let surface_timestamp =
                            Duration::from_nanos(image.timestamp().unwrap() as u64);
                        let timestamp = if render_immediately {
                            immediate_timestamps.resolve(surface_timestamp)
                        } else {
                            surface_timestamp
                        };

                        if let Some(callback) = frame_result_callback.upgrade() {
                            callback(Ok(timestamp));
                        }

                        ImageAcquireOutcome::Image(timestamp, FakeThreadSafe(image))
                    }
                    Ok(e) => {
                        error!("ImageReader error: {e:?}");
                        ImageAcquireOutcome::PopFront
                    }
                    Err(e) => {
                        error!("ImageReader error: {e}");
                        ImageAcquireOutcome::ClearQueue
                    }
                },
            );
        }
    }))?;

    // Android NDK documentation notes that registering a buffer-removed listener is required
    // when acquired hardware buffers are consumed externally.
    image_reader.set_buffer_removed_listener(Box::new(|_, _| ()))?;

    let decoder = decoder_guard.decoder();

    {
        let mut decoder_lock = decoder_sink.lock();
        *decoder_lock = Some(Arc::clone(decoder));
    }
    startup_notifier.mark_ready();

    let mut error_counter = 0;
    while running.value() {
        match decoder.dequeue_output_buffer(output_dequeue_timeout) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                // The buffer timestamp is actually nanoseconds
                let presentation_time_ns = buffer.info().presentation_time_us();

                let release_result = if render_immediately {
                    immediate_timestamps.push(presentation_time_ns);
                    let res = decoder.release_output_buffer(buffer, true);
                    if res.is_err() {
                        immediate_timestamps.rollback_last();
                    }
                    res
                } else {
                    decoder.release_output_buffer_at_time(buffer, presentation_time_ns)
                };
                if let Err(e) = release_result {
                    error!("Decoder dequeue error: {e}");
                }
            }
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => continue,
            Ok(i) => info!("Decoder dequeue event: {i:?}"),
            Err(e) => {
                error!("Decoder dequeue error: {e}");

                error_counter += 1;
                if error_counter > 10 {
                    bail!("Too many decoder errors: {e}");
                }

                // lessen logcat flood (just in case)
                thread::sleep(hisi::output_error_backoff(error_counter));

                continue;
            }
        }

        error_counter = 0;
    }

    Ok(())
}

// Create a sink/source pair
pub fn video_decoder_split(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> Result<(VideoDecoderSink, VideoDecoderSource)> {
    let running = Arc::new(RelaxedAtomic::new(true));
    let decoder_sink = Arc::new(Mutex::new(None::<SharedMediaCodec>));
    let startup_notifier = Arc::new(DecoderStartupNotifier::new());
    let image_queue = Arc::new(Mutex::new(VecDeque::<QueuedImage>::new()));
    let frame_available_notifier = Arc::new(Condvar::new());
    let huawei_profile =
        hisi::HuaweiDecoderProfile::detect(config.codec, config.force_software_decoder);

    let dequeue_thread = thread::Builder::new()
        .name(DEQUEUE_THREAD_NAME.into())
        .spawn({
            let config = config.clone();
            let running = Arc::clone(&running);
            let decoder_sink = Arc::clone(&decoder_sink);
            let startup_notifier = Arc::clone(&startup_notifier);
            let image_queue = Arc::clone(&image_queue);
            let frame_available_notifier = Arc::clone(&frame_available_notifier);
            move || {
                let _startup_guard = StartupFailureGuard::new(Arc::clone(&startup_notifier));
                alvr_system_info::set_current_thread_priority(
                    DEQUEUE_THREAD_NAME,
                    DEQUEUE_THREAD_PRIORITY,
                );

                const MAX_BUFFERING_FRAMES: usize = 10;
                let mut image_reader = match create_image_reader(
                    huawei_profile.image_reader_max_images(MAX_BUFFERING_FRAMES),
                ) {
                    Ok(reader) => reader,
                    Err(e) => {
                        startup_notifier
                            .mark_failed(format!("Failed to create decoder ImageReader: {e:#}"));
                        return None;
                    }
                };

                let frame_result_callback = Arc::new(frame_result_callback);

                if let Err(e) = decoder_lifecycle(
                    config,
                    csd_0,
                    Arc::downgrade(&frame_result_callback),
                    Arc::clone(&running),
                    decoder_sink,
                    Arc::clone(&startup_notifier),
                    Arc::clone(&image_queue),
                    Arc::clone(&frame_available_notifier),
                    &mut image_reader,
                ) && !startup_notifier.mark_failed(format!("{e:#}"))
                {
                    frame_result_callback(Err(e));
                }

                {
                    let _image_queue_lock = image_queue.lock();
                    running.set(false);
                }
                if let Err(e) = image_reader.set_image_listener(Box::new(|_| ())) {
                    warn!("Failed to clear ImageReader image listener: {e}");
                }
                if let Err(e) = image_reader.set_buffer_removed_listener(Box::new(|_, _| ())) {
                    warn!("Failed to clear ImageReader buffer removed listener: {e}");
                }
                {
                    let mut image_queue_lock = image_queue.lock();
                    image_queue_lock.clear();
                }
                frame_available_notifier.notify_all();
                Some(FakeThreadSafe(image_reader))
            }
        })
        .context("Failed to spawn video decoder dequeue thread")?;

    // Make sure the decoder is ready: we don't want to try to enqueue frame and lose them, to avoid
    // image corruption.
    if let Err(e) = startup_notifier.wait() {
        running.set(false);
        let _ = dequeue_thread.join();
        return Err(e);
    }

    let sink = VideoDecoderSink {
        inner: decoder_sink,
        input_dequeue_timeout: huawei_profile.input_dequeue_timeout(),
    };
    let source = VideoDecoderSource {
        running,
        dequeue_thread: Some(dequeue_thread),
        image_queue,
        frame_available_notifier,
        config,
        buffering_running_average: 0.0,
        huawei_profile,
        retained_frame: None,
        logged_retained_frame_reuse: false,
    };

    Ok((sink, source))
}

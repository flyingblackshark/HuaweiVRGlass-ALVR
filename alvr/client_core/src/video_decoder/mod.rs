#[cfg(target_os = "android")]
mod android;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
use alvr_common::{
    anyhow::{anyhow, Result},
    parking_lot::{Condvar, Mutex},
};
use alvr_session::{CodecType, MediacodecProperty};
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
use std::{collections::VecDeque, ffi::c_void, sync::Arc, time::Duration};

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const SOFTWARE_FALLBACK_IMAGE_READER_MAX_IMAGES: usize = 10;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const DEFAULT_OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug)]
pub struct DequeuedFrame {
    pub timestamp: Duration,
    pub buffer_ptr: *mut c_void,
    pub is_reused: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct VideoDecoderConfig {
    pub codec: CodecType,
    pub force_software_decoder: bool,
    pub use_hisi_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub image_reader_max_images: usize,
    pub prefer_latest_frame: bool,
    pub retain_last_frame: bool,
    pub render_output_immediately: bool,
    pub configured_frame_size: Option<(u32, u32)>,
    pub options: Vec<(String, MediacodecProperty)>,
    pub config_buffer: Vec<u8>,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecoderStartupState {
    Starting,
    Ready,
    Failed(String),
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct DecoderStartupNotifier {
    state: Mutex<DecoderStartupState>,
    condvar: Condvar,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl DecoderStartupNotifier {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(DecoderStartupState::Starting),
            condvar: Condvar::new(),
        }
    }

    pub fn mark_ready(&self) -> bool {
        let mut state = self.state.lock();
        if matches!(*state, DecoderStartupState::Starting) {
            *state = DecoderStartupState::Ready;
            self.condvar.notify_all();
            true
        } else {
            false
        }
    }

    pub fn mark_failed(&self, error: impl Into<String>) -> bool {
        let mut state = self.state.lock();
        if matches!(*state, DecoderStartupState::Starting) {
            *state = DecoderStartupState::Failed(error.into());
            self.condvar.notify_all();
            true
        } else {
            false
        }
    }

    pub fn wait(&self) -> Result<()> {
        let mut state = self.state.lock();
        while matches!(*state, DecoderStartupState::Starting) {
            self.condvar.wait(&mut state);
        }

        match &*state {
            DecoderStartupState::Ready => Ok(()),
            DecoderStartupState::Failed(error) => Err(anyhow!("{error}")),
            DecoderStartupState::Starting => unreachable!(),
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct StartupFailureGuard {
    notifier: Arc<DecoderStartupNotifier>,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl StartupFailureGuard {
    pub fn new(notifier: Arc<DecoderStartupNotifier>) -> Self {
        Self { notifier }
    }
}

impl Drop for StartupFailureGuard {
    fn drop(&mut self) {
        self.notifier
            .mark_failed("Video decoder thread exited before signaling startup completion");
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveDecoderBackend {
    HiSilicon,
    StandardHardware,
    Software,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveDecoderParams {
    pub backend: ActiveDecoderBackend,
    pub image_reader_max_images: usize,
    pub dequeue_timeout: Duration,
    pub render_output_immediately: bool,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl ActiveDecoderParams {
    pub fn for_backend(
        config: &VideoDecoderConfig,
        backend: ActiveDecoderBackend,
        hisi_dequeue_timeout: Duration,
    ) -> Self {
        match backend {
            ActiveDecoderBackend::HiSilicon => Self {
                backend,
                image_reader_max_images: config.image_reader_max_images,
                dequeue_timeout: hisi_dequeue_timeout,
                render_output_immediately: config.render_output_immediately,
            },
            ActiveDecoderBackend::Software => Self {
                backend,
                image_reader_max_images: if config.use_hisi_decoder {
                    SOFTWARE_FALLBACK_IMAGE_READER_MAX_IMAGES
                } else {
                    config.image_reader_max_images
                },
                dequeue_timeout: DEFAULT_OUTPUT_DEQUEUE_TIMEOUT,
                render_output_immediately: false,
            },
            ActiveDecoderBackend::StandardHardware => Self {
                backend,
                image_reader_max_images: config.image_reader_max_images,
                dequeue_timeout: DEFAULT_OUTPUT_DEQUEUE_TIMEOUT,
                render_output_immediately: config.render_output_immediately,
            },
        }
    }

    pub fn queue_capacity(&self, config: &VideoDecoderConfig) -> usize {
        // 2x: keep the target buffering in the middle of the max amount of queuable frames
        let available_buffering_frames = (2. * config.max_buffering_frames).ceil() as usize;
        if config.prefer_latest_frame || config.retain_last_frame {
            // acquireLatestImage needs at least two unacquired slots to discard stale frames.
            self.image_reader_max_images.saturating_sub(2).max(1)
        } else {
            available_buffering_frames
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImmediateTimestampResolution {
    pub timestamp: Duration,
    pub skipped_frames: usize,
    pub missing_timestamp: bool,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn resolve_immediate_render_timestamp(
    timestamps: &mut VecDeque<Duration>,
    surface_timestamp: Duration,
) -> ImmediateTimestampResolution {
    let recovered_timestamp = Duration::from_nanos(surface_timestamp.as_nanos() as u64 / 1000);

    if let Some(index) = timestamps
        .iter()
        .position(|timestamp| *timestamp == recovered_timestamp)
    {
        timestamps.drain(..=index);
        return ImmediateTimestampResolution {
            timestamp: recovered_timestamp,
            skipped_frames: index,
            missing_timestamp: false,
        };
    }

    let mut skipped_frames = 0;
    while timestamps
        .front()
        .is_some_and(|timestamp| *timestamp < recovered_timestamp)
    {
        timestamps.pop_front();
        skipped_frames += 1;
    }

    if let Some(timestamp) = timestamps.pop_front() {
        ImmediateTimestampResolution {
            timestamp,
            skipped_frames,
            missing_timestamp: false,
        }
    } else {
        ImmediateTimestampResolution {
            timestamp: surface_timestamp,
            skipped_frames,
            missing_timestamp: true,
        }
    }
}

pub struct VideoDecoderSink {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSink,
}

impl VideoDecoderSink {
    // returns true if frame has been successfully enqueued
    #[allow(unused_variables)]
    pub fn push_nal(&mut self, timestamp: Duration, nal: &[u8]) -> bool {
        #[cfg(target_os = "android")]
        {
            alvr_common::show_err(self.inner.push_frame_nal(timestamp, nal)).unwrap_or(false)
        }
        #[cfg(not(target_os = "android"))]
        false
    }
}

pub struct VideoDecoderSource {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSource,
}

impl VideoDecoderSource {
    /// If a frame is available, return the timestamp, the AHardwareBuffer, and whether it is reused.
    pub fn get_frame(&mut self) -> Option<DequeuedFrame> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame()
        }
        #[cfg(not(target_os = "android"))]
        None
    }
}

// report_frame_decoded: (target_timestamp: Duration) -> ()
#[allow(unused_variables)]
pub fn create_decoder(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> Result<(VideoDecoderSink, VideoDecoderSource)> {
    #[cfg(target_os = "android")]
    {
        let (sink, source) = android::video_decoder_split(
            config.clone(),
            config.config_buffer,
            report_frame_decoded,
        )?;

        Ok((
            VideoDecoderSink { inner: sink },
            VideoDecoderSource { inner: source },
        ))
    }
    #[cfg(not(target_os = "android"))]
    Ok((VideoDecoderSink {}, VideoDecoderSource {}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn startup_notifier_wakes_on_ready() {
        let notifier = Arc::new(DecoderStartupNotifier::new());
        let bg = Arc::clone(&notifier);

        let handle = thread::spawn(move || {
            let _guard = StartupFailureGuard::new(Arc::clone(&bg));
            assert!(bg.mark_ready());
        });

        assert!(notifier.wait().is_ok());
        handle.join().unwrap();
    }

    #[test]
    fn startup_notifier_wakes_on_image_reader_or_setup_failure() {
        let notifier = Arc::new(DecoderStartupNotifier::new());
        let bg = Arc::clone(&notifier);

        let handle = thread::spawn(move || {
            let _guard = StartupFailureGuard::new(Arc::clone(&bg));
            assert!(bg.mark_failed("ImageReader::new_with_usage failed"));
        });

        let err = notifier.wait().unwrap_err();
        assert!(err.to_string().contains("ImageReader::new_with_usage"));
        handle.join().unwrap();
    }

    #[test]
    fn startup_notifier_guard_wakes_on_early_exit_or_panic() {
        let notifier = Arc::new(DecoderStartupNotifier::new());
        let bg = Arc::clone(&notifier);

        let handle = thread::spawn(move || {
            let _guard = StartupFailureGuard::new(bg);
            panic!("simulated panic during decoder startup");
        });

        let err = notifier.wait().unwrap_err();
        assert!(err.to_string().contains("exited before signaling"));
        assert!(handle.join().is_err());
    }

    #[test]
    fn startup_notifier_ignores_late_failure_after_ready() {
        let notifier = DecoderStartupNotifier::new();
        assert!(notifier.mark_ready());
        assert!(!notifier.mark_failed("runtime error after ready"));
        assert!(notifier.wait().is_ok());
    }

    #[test]
    fn active_decoder_params_switch_to_software_defaults_on_hisi_fallback() {
        let config = VideoDecoderConfig {
            use_hisi_decoder: true,
            image_reader_max_images: 3,
            retain_last_frame: true,
            render_output_immediately: true,
            max_buffering_frames: 1.0,
            ..Default::default()
        };
        let hisi_timeout = Duration::from_millis(20);

        let hisi_params = ActiveDecoderParams::for_backend(
            &config,
            ActiveDecoderBackend::HiSilicon,
            hisi_timeout,
        );
        assert_eq!(hisi_params.image_reader_max_images, 3);
        assert_eq!(hisi_params.dequeue_timeout, Duration::from_millis(20));
        assert!(hisi_params.render_output_immediately);
        assert_eq!(hisi_params.queue_capacity(&config), 1);

        let sw_params =
            ActiveDecoderParams::for_backend(&config, ActiveDecoderBackend::Software, hisi_timeout);
        assert_eq!(sw_params.image_reader_max_images, 10);
        assert_eq!(sw_params.dequeue_timeout, Duration::from_millis(1));
        assert!(!sw_params.render_output_immediately);
        assert_eq!(sw_params.queue_capacity(&config), 8);
    }

    #[test]
    fn immediate_timestamp_exact_match_after_dropped_frames() {
        let mut queue = VecDeque::from([
            Duration::from_nanos(1_000),
            Duration::from_nanos(2_000),
            Duration::from_nanos(3_000),
            Duration::from_nanos(4_000),
        ]);

        let result =
            resolve_immediate_render_timestamp(&mut queue, Duration::from_nanos(3_000_000));
        assert_eq!(result.timestamp, Duration::from_nanos(3_000));
        assert_eq!(result.skipped_frames, 2);
        assert!(!result.missing_timestamp);
        assert_eq!(queue, VecDeque::from([Duration::from_nanos(4_000)]));
    }

    #[test]
    fn immediate_timestamp_prunes_strictly_older_entries_on_mismatch() {
        let mut queue = VecDeque::from([
            Duration::from_nanos(1_000),
            Duration::from_nanos(2_000),
            Duration::from_nanos(3_000),
            Duration::from_nanos(4_000),
        ]);

        // Recovered timestamp is 2_500 ns (strictly newer than 1_000 and 2_000, not an exact match)
        let result =
            resolve_immediate_render_timestamp(&mut queue, Duration::from_nanos(2_500_000));
        assert_eq!(result.timestamp, Duration::from_nanos(3_000));
        assert_eq!(result.skipped_frames, 2);
        assert!(!result.missing_timestamp);
        assert_eq!(queue, VecDeque::from([Duration::from_nanos(4_000)]));
    }

    #[test]
    fn immediate_timestamp_drains_all_older_and_falls_back_when_empty() {
        let mut queue = VecDeque::from([Duration::from_nanos(1_000), Duration::from_nanos(2_000)]);

        let surface_ts = Duration::from_nanos(5_000_000);
        let result = resolve_immediate_render_timestamp(&mut queue, surface_ts);
        assert_eq!(result.timestamp, surface_ts);
        assert_eq!(result.skipped_frames, 2);
        assert!(result.missing_timestamp);
        assert!(queue.is_empty());
    }
}

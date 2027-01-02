#[cfg(target_os = "android")]
mod android;

#[path = "android/hisi.rs"]
pub mod hisi;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
use alvr_common::{
    RelaxedAtomic,
    anyhow::{Result, anyhow},
    parking_lot::{Condvar, Mutex},
    warn,
};
use alvr_session::{CodecType, MediacodecProperty};
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const SOFTWARE_FALLBACK_IMAGE_READER_MAX_IMAGES: usize = 10;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const DEFAULT_OUTPUT_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(1);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const DEQUEUE_THREAD_NAME: &str = "alvr-decode-out";
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const DEQUEUE_THREAD_PRIORITY: alvr_system_info::AndroidThreadPriority =
    alvr_system_info::AndroidThreadPriority::UrgentDisplay;

#[derive(Clone, Copy, Debug)]
pub struct DecodedFrame {
    pub timestamp: Duration,
    pub buffer_ptr: *mut c_void,
    pub is_reused: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct VideoDecoderConfig {
    pub codec: CodecType,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub configured_frame_size: Option<(u32, u32)>,
    pub options: Vec<(String, MediacodecProperty)>,
    pub config_buffer: Vec<u8>,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct QueuedFrame<T> {
    pub timestamp: Duration,
    pub image: T,
    pub in_use: bool,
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn dequeue_frame_from_queue<T, R>(
    image_queue: &Mutex<VecDeque<QueuedFrame<T>>>,
    frame_available_notifier: &Condvar,
    running: &RelaxedAtomic,
    config: &VideoDecoderConfig,
    retain_last_frame: bool,
    buffering_running_average: &mut f32,
    retained_frame: &mut Option<QueuedFrame<T>>,
    logged_retained_frame_reuse: &mut bool,
    deadline: Option<Instant>,
    mut extract_buffer: impl FnMut(&mut T) -> R,
) -> Option<(Duration, R, bool)> {
    let mut image_queue_lock = image_queue.lock();

    if retain_last_frame {
        if let Some(deadline) = deadline {
            while image_queue_lock.is_empty() && running.value() {
                if frame_available_notifier
                    .wait_until(&mut image_queue_lock, deadline)
                    .timed_out()
                {
                    break;
                }
            }
        }

        *buffering_running_average = *buffering_running_average * config.buffering_history_weight
            + image_queue_lock.len() as f32 * (1. - config.buffering_history_weight);

        let is_reused = if let Some(mut newest_frame) = image_queue_lock.pop_back() {
            newest_frame.in_use = true;
            image_queue_lock.clear();
            *retained_frame = Some(newest_frame);
            false
        } else {
            if retained_frame.is_some() && !*logged_retained_frame_reuse {
                warn!("Reusing the last decoded frame during decoder underflow");
                *logged_retained_frame_reuse = true;
            }
            true
        };

        return retained_frame
            .as_mut()
            .map(|frame| (frame.timestamp, extract_buffer(&mut frame.image), is_reused));
    }

    if let Some(queued_image) = image_queue_lock.front()
        && queued_image.in_use
    {
        // image is released and ready to be reused by the decoder
        image_queue_lock.pop_front();
    }

    if let Some(deadline) = deadline {
        while image_queue_lock.is_empty() && running.value() {
            if frame_available_notifier
                .wait_until(&mut image_queue_lock, deadline)
                .timed_out()
            {
                break;
            }
        }
    }

    // use running average to give more weight to recent samples
    *buffering_running_average = *buffering_running_average * config.buffering_history_weight
        + image_queue_lock.len() as f32 * (1. - config.buffering_history_weight);
    if *buffering_running_average > config.max_buffering_frames {
        image_queue_lock.pop_front();
    }

    if let Some(queued_image) = image_queue_lock.front_mut() {
        queued_image.in_use = true;

        Some((
            queued_image.timestamp,
            extract_buffer(&mut queued_image.image),
            false,
        ))
    } else {
        None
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
    pub fn get_frame(&mut self) -> Option<DecodedFrame> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame()
        }
        #[cfg(not(target_os = "android"))]
        None
    }

    /// Wait on a condvar until a fresh frame arrives or `deadline` expires.
    /// When `retain_last_frame` is active (Huawei) and no fresh frame arrives before `deadline`,
    /// returns the retained frame with `is_reused = true`.
    #[allow(unused_variables)]
    pub fn get_frame_until(&mut self, deadline: Instant) -> Option<DecodedFrame> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame_until(deadline)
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
    fn startup_notifier_signals_ready_and_failure() {
        let ok_notifier = Arc::new(DecoderStartupNotifier::new());
        assert!(ok_notifier.mark_ready());
        assert!(!ok_notifier.mark_failed("late error"));
        assert!(ok_notifier.wait().is_ok());

        let err_notifier = Arc::new(DecoderStartupNotifier::new());
        {
            let _guard = StartupFailureGuard::new(Arc::clone(&err_notifier));
        }
        assert!(err_notifier.wait().is_err());
    }

    #[test]
    fn retain_last_frame_waits_for_fresh_frame_before_deadline() {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let notifier = Arc::new(Condvar::new());
        let running = Arc::new(RelaxedAtomic::new(true));
        let config = VideoDecoderConfig {
            max_buffering_frames: 2.0,
            buffering_history_weight: 0.9,
            ..Default::default()
        };
        let mut buffering_avg = 0.0;
        let mut retained = Some(QueuedFrame {
            timestamp: Duration::from_millis(10),
            image: 1_usize,
            in_use: true,
        });
        let mut logged_reuse = false;

        let producer = thread::spawn({
            let queue = Arc::clone(&queue);
            let notifier = Arc::clone(&notifier);
            move || {
                thread::sleep(Duration::from_millis(10));
                queue.lock().push_back(QueuedFrame {
                    timestamp: Duration::from_millis(24),
                    image: 2_usize,
                    in_use: false,
                });
                notifier.notify_one();
            }
        });

        let frame = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            true,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(Instant::now() + Duration::from_millis(100)),
            |img| *img,
        )
        .unwrap();
        producer.join().unwrap();

        assert_eq!(frame.0, Duration::from_millis(24));
        assert_eq!(frame.1, 2);
        assert!(!frame.2);
    }

    #[test]
    fn dequeue_thread_config_matches_android_limits_and_priority() {
        // Linux TASK_COMM_LEN is 16 bytes including the trailing NUL terminator.
        assert_eq!(DEQUEUE_THREAD_NAME, "alvr-decode-out");
        assert!(DEQUEUE_THREAD_NAME.len() < 16);
        assert_eq!(
            DEQUEUE_THREAD_PRIORITY,
            alvr_system_info::AndroidThreadPriority::UrgentDisplay
        );
        assert_eq!(DEQUEUE_THREAD_PRIORITY.as_nice(), -8);
    }
}

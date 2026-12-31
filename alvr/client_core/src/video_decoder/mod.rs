#[cfg(target_os = "android")]
mod android;

use alvr_common::anyhow::Result;
#[cfg(any(target_os = "android", test))]
use alvr_common::{
    parking_lot::{Condvar, Mutex},
    warn, RelaxedAtomic,
};
use alvr_session::{CodecType, MediacodecProperty};
#[cfg(any(target_os = "android", test))]
use std::collections::VecDeque;
use std::time::{Duration, Instant};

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

pub struct DecodedFrame {
    pub timestamp: Duration,
    pub buffer_ptr: *mut std::ffi::c_void,
    pub is_reused: bool,
}

#[cfg(any(target_os = "android", test))]
pub(crate) struct QueuedFrame<T> {
    pub timestamp: Duration,
    pub image: T,
    pub in_use: bool,
}

#[cfg(any(target_os = "android", test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn dequeue_frame_from_queue<T, R>(
    image_queue: &Mutex<VecDeque<QueuedFrame<T>>>,
    frame_available_notifier: &Condvar,
    running: &RelaxedAtomic,
    config: &VideoDecoderConfig,
    buffering_running_average: &mut f32,
    retained_frame: &mut Option<QueuedFrame<T>>,
    logged_retained_frame_reuse: &mut bool,
    deadline: Option<Instant>,
    mut extract_buffer: impl FnMut(&mut T) -> R,
) -> Option<(Duration, R, bool)> {
    let mut image_queue_lock = image_queue.lock();

    if config.retain_last_frame {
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
                warn!("[HVR-DIAG] Reusing the last decoded frame during decoder underflow");
                *logged_retained_frame_reuse = true;
            }
            true
        };

        return retained_frame
            .as_mut()
            .map(|frame| (frame.timestamp, extract_buffer(&mut frame.image), is_reused));
    }

    if let Some(queued_image) = image_queue_lock.front() {
        if queued_image.in_use {
            // image is released and ready to be reused by the decoder
            image_queue_lock.pop_front();
        }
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
        // TODO: add back when implementing proper phase sync
        //warn!("Video frame queue underflow!");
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
    /// If a frame is available, return the timestamp and the AHardwareBuffer.
    pub fn get_frame(&mut self) -> Option<(Duration, *mut std::ffi::c_void)> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame()
        }
        #[cfg(not(target_os = "android"))]
        None
    }

    /// Wait until a fresh frame is available or `deadline` expires.
    /// When `retain_last_frame` is enabled and no fresh frame arrives before `deadline`,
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
) -> (VideoDecoderSink, VideoDecoderSource) {
    #[cfg(target_os = "android")]
    {
        let (sink, source) = android::video_decoder_split(
            config.clone(),
            config.config_buffer,
            report_frame_decoded,
        )
        .unwrap();

        (
            VideoDecoderSink { inner: sink },
            VideoDecoderSource { inner: source },
        )
    }
    #[cfg(not(target_os = "android"))]
    (VideoDecoderSink {}, VideoDecoderSource {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, thread};

    fn test_config(retain_last_frame: bool) -> VideoDecoderConfig {
        VideoDecoderConfig {
            max_buffering_frames: 2.0,
            buffering_history_weight: 0.9,
            retain_last_frame,
            ..Default::default()
        }
    }

    #[test]
    fn retain_last_frame_waits_for_fresh_frame_before_deadline() {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let notifier = Arc::new(Condvar::new());
        let running = Arc::new(RelaxedAtomic::new(true));
        let config = test_config(true);
        let mut buffering_avg = 0.0;
        let mut retained = Some(QueuedFrame {
            timestamp: Duration::from_millis(10),
            image: 1_usize,
            in_use: true,
        });
        let mut logged_reuse = false;

        let producer_queue = Arc::clone(&queue);
        let producer_notifier = Arc::clone(&notifier);
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(3));
            let mut lock = producer_queue.lock();
            lock.push_back(QueuedFrame {
                timestamp: Duration::from_millis(20),
                image: 2_usize,
                in_use: false,
            });
            lock.push_back(QueuedFrame {
                timestamp: Duration::from_millis(30),
                image: 3_usize,
                in_use: false,
            });
            producer_notifier.notify_one();
        });

        let start = Instant::now();
        let deadline = start + Duration::from_micros(11_400);
        let frame = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(deadline),
            |id| *id,
        );
        let elapsed = start.elapsed();
        producer.join().unwrap();

        assert_eq!(frame, Some((Duration::from_millis(30), 3_usize, false)));
        assert!(
            elapsed < Duration::from_millis(11),
            "expected wakeup before deadline, got {elapsed:?}"
        );
        assert!(queue.lock().is_empty());
        assert_eq!(retained.as_ref().map(|f| f.image), Some(3_usize));
    }

    #[test]
    fn retain_last_frame_returns_retained_on_timeout() {
        let queue = Mutex::new(VecDeque::<QueuedFrame<usize>>::new());
        let notifier = Condvar::new();
        let running = RelaxedAtomic::new(true);
        let config = test_config(true);
        let mut buffering_avg = 0.0;
        let mut retained = Some(QueuedFrame {
            timestamp: Duration::from_millis(10),
            image: 42_usize,
            in_use: true,
        });
        let mut logged_reuse = false;

        let start = Instant::now();
        let deadline = start + Duration::from_millis(8);
        let frame = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(deadline),
            |id| *id,
        );
        let elapsed = start.elapsed();

        assert_eq!(frame, Some((Duration::from_millis(10), 42_usize, true)));
        assert!(
            elapsed >= Duration::from_millis(7),
            "expected wait until deadline, got {elapsed:?}"
        );
        assert!(logged_reuse);
    }

    #[test]
    fn standard_path_releases_in_use_waits_for_push_and_times_out_to_none() {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        queue.lock().push_back(QueuedFrame {
            timestamp: Duration::from_millis(10),
            image: 1_usize,
            in_use: true,
        });
        let notifier = Arc::new(Condvar::new());
        let running = Arc::new(RelaxedAtomic::new(true));
        let config = test_config(false);
        let mut buffering_avg = 0.0;
        let mut retained = None;
        let mut logged_reuse = false;

        let producer_queue = Arc::clone(&queue);
        let producer_notifier = Arc::clone(&notifier);
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(3));
            let mut lock = producer_queue.lock();
            lock.push_back(QueuedFrame {
                timestamp: Duration::from_millis(20),
                image: 2_usize,
                in_use: false,
            });
            producer_notifier.notify_one();
        });

        let start = Instant::now();
        let frame = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(start + Duration::from_millis(20)),
            |id| *id,
        );
        let elapsed = start.elapsed();
        producer.join().unwrap();

        assert_eq!(frame, Some((Duration::from_millis(20), 2_usize, false)));
        assert!(
            elapsed < Duration::from_millis(15),
            "expected prompt wakeup on push, got {elapsed:?}"
        );

        // Next call releases the in_use frame (id=2) and times out with None.
        let timeout_start = Instant::now();
        let empty = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(timeout_start + Duration::from_millis(6)),
            |id| *id,
        );
        assert_eq!(empty, None);
        assert!(queue.lock().is_empty());
    }

    #[test]
    fn non_blocking_mode_and_shutdown_do_not_wait() {
        let queue = Arc::new(Mutex::new(VecDeque::<QueuedFrame<usize>>::new()));
        let notifier = Arc::new(Condvar::new());
        let running = Arc::new(RelaxedAtomic::new(true));
        let config = test_config(true);
        let mut buffering_avg = 0.0;
        let mut retained = Some(QueuedFrame {
            timestamp: Duration::from_millis(10),
            image: 7_usize,
            in_use: true,
        });
        let mut logged_reuse = false;

        // Non-blocking (deadline = None) returns immediately.
        let start = Instant::now();
        let frame = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &config,
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            None,
            |id| *id,
        );
        assert_eq!(frame, Some((Duration::from_millis(10), 7_usize, true)));
        assert!(start.elapsed() < Duration::from_millis(5));

        // Shutdown wakes a blocked waiter immediately before a long deadline.
        let shutdown_queue = Arc::clone(&queue);
        let shutdown_notifier = Arc::clone(&notifier);
        let shutdown_running = Arc::clone(&running);
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(3));
            {
                let _lock = shutdown_queue.lock();
                shutdown_running.set(false);
            }
            shutdown_notifier.notify_all();
        });

        let wait_start = Instant::now();
        let _ = dequeue_frame_from_queue(
            &queue,
            &notifier,
            &running,
            &test_config(false),
            &mut buffering_avg,
            &mut retained,
            &mut logged_reuse,
            Some(wait_start + Duration::from_secs(5)),
            |id| *id,
        );
        stopper.join().unwrap();
        assert!(
            wait_start.elapsed() < Duration::from_millis(100),
            "expected immediate exit on shutdown"
        );
    }
}

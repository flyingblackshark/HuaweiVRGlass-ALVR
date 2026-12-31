use alvr_common::SlidingWindowAverage;
use alvr_packets::ClientStatistics;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

struct HistoryFrame {
    input_acquired: Instant,
    video_packet_received: Instant,
    client_stats: ClientStatistics,
    compositor_started: bool,
    submitted: bool,
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    prev_vsync: Instant,
    total_pipeline_latency_average: SlidingWindowAverage<Duration>,
    steamvr_pipeline_latency: Duration,
}

impl StatisticsManager {
    pub fn new(
        max_history_size: usize,
        nominal_server_frame_interval: Duration,
        steamvr_pipeline_frames: f32,
    ) -> Self {
        Self {
            max_history_size,
            history_buffer: VecDeque::new(),
            prev_vsync: Instant::now(),
            total_pipeline_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
            steamvr_pipeline_latency: Duration::from_secs_f32(
                steamvr_pipeline_frames * nominal_server_frame_interval.as_secs_f32(),
            ),
        }
    }

    pub fn report_input_acquired(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                input_acquired: Instant::now(),
                // this is just a placeholder because Instant does not have a default value
                video_packet_received: Instant::now(),
                client_stats: ClientStatistics {
                    target_timestamp,
                    ..Default::default()
                },
                compositor_started: false,
                submitted: false,
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_video_packet_received(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.video_packet_received = Instant::now();
        }
    }

    pub fn report_frame_decoded(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.video_decode =
                Instant::now().saturating_duration_since(frame.video_packet_received);
        }
    }

    pub fn report_compositor_start(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            if frame.compositor_started || frame.submitted {
                return;
            }

            frame.compositor_started = true;
            frame.client_stats.video_decoder_queue = Instant::now().saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by ALVR and
    // should be reported by the VR runtime.
    // Returns false if the timestamp was already submitted.
    pub fn report_submit(&mut self, target_timestamp: Duration, vsync_queue: Duration) -> bool {
        let now = Instant::now();

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            if frame.submitted {
                return false;
            }

            frame.submitted = true;
            frame.client_stats.rendering = now.saturating_duration_since(
                frame.video_packet_received
                    + frame.client_stats.video_decode
                    + frame.client_stats.video_decoder_queue,
            );
            frame.client_stats.vsync_queue = vsync_queue;
            frame.client_stats.total_pipeline_latency =
                now.saturating_duration_since(frame.input_acquired) + vsync_queue;
            self.total_pipeline_latency_average
                .submit_sample(frame.client_stats.total_pipeline_latency);

            let vsync = now + vsync_queue;
            frame.client_stats.frame_interval = vsync.saturating_duration_since(self.prev_vsync);
            self.prev_vsync = vsync;
        }

        true
    }

    pub fn summary(&self, target_timestamp: Duration) -> Option<ClientStatistics> {
        self.history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
            .map(|frame| frame.client_stats.clone())
    }

    // latency used for head prediction
    pub fn average_total_pipeline_latency(&self) -> Duration {
        self.total_pipeline_latency_average.get_average()
    }

    // latency used for controllers/trackers prediction
    pub fn tracker_prediction_offset(&self) -> Duration {
        self.total_pipeline_latency_average
            .get_average()
            .saturating_sub(self.steamvr_pipeline_latency)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn duplicate_compositor_start_and_submit_do_not_mutate_metrics() {
        let mut stats = StatisticsManager::new(10, Duration::from_millis(14), 1.0);
        let ts = Duration::from_millis(100);

        stats.report_input_acquired(ts);
        thread::sleep(Duration::from_millis(5));
        stats.report_video_packet_received(ts);
        thread::sleep(Duration::from_millis(5));
        stats.report_frame_decoded(ts);
        thread::sleep(Duration::from_millis(5));
        stats.report_compositor_start(ts);
        thread::sleep(Duration::from_millis(5));

        assert!(stats.report_submit(ts, Duration::from_millis(3)));

        let first_summary = stats.summary(ts).expect("summary should exist");
        let first_avg = stats.average_total_pipeline_latency();

        // Simulate decoder underflow reusing the same frame much later
        thread::sleep(Duration::from_millis(25));
        stats.report_compositor_start(ts);
        assert!(!stats.report_submit(ts, Duration::from_millis(12)));

        let second_summary = stats.summary(ts).expect("summary should still exist");
        let second_avg = stats.average_total_pipeline_latency();

        assert_eq!(second_avg, first_avg);
        assert_eq!(
            second_summary.video_decoder_queue,
            first_summary.video_decoder_queue
        );
        assert_eq!(second_summary.rendering, first_summary.rendering);
        assert_eq!(second_summary.vsync_queue, first_summary.vsync_queue);
        assert_eq!(
            second_summary.total_pipeline_latency,
            first_summary.total_pipeline_latency
        );
        assert_eq!(second_summary.frame_interval, first_summary.frame_interval);
    }
}

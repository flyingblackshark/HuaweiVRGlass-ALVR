use alvr_session::AudioBufferingConfig;
use std::{
    cell::UnsafeCell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

const SCALE_SHIFT: u32 = 15;
const SCALE_ONE: i32 = 1 << SCALE_SHIFT;
const MIN_RING_CAPACITY: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputPerformanceMode {
    LowLatency,
    None,
    PowerSaving,
}

/// Choose an AAudio performance mode that balances latency and wakeup frequency
/// against the configured buffering headroom.
///
/// Never selects `PowerSaving`, as Android deep-buffer offload callbacks (80-200 ms) are
/// incompatible with real-time VR streaming audio.
pub fn select_output_performance_mode(config: &AudioBufferingConfig) -> OutputPerformanceMode {
    if config.average_buffering_ms <= 20 {
        OutputPerformanceMode::LowLatency
    } else {
        OutputPerformanceMode::None
    }
}

/// Convert a signed 16-bit PCM sample to normalized `f32` in `[-1.0, 1.0)`.
#[inline]
pub fn i16_to_f32_sample(sample: i16) -> f32 {
    sample as f32 * (1.0 / 32768.0)
}

#[inline]
fn fade_gain_in(frame_idx: usize, fade_frames: usize) -> i32 {
    debug_assert!(fade_frames > 0);
    ((frame_idx as u64 * SCALE_ONE as u64) / fade_frames as u64) as i32
}

#[inline]
fn scale_i16_q15(sample: i16, gain: i32) -> i16 {
    ((sample as i32 * gain) >> SCALE_SHIFT).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[inline]
fn crossfade_i16_q15(old_sample: i16, new_sample: i16, gain_in: i32) -> i16 {
    let gain_out = SCALE_ONE - gain_in;
    let blended = old_sample as i32 * gain_out + new_sample as i32 * gain_in;
    (blended >> SCALE_SHIFT).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Apply a linear fade-in over the first `fade_frames` frames in-place using `i32` widening.
pub fn fade_in_i16(samples: &mut [i16], channels: usize, fade_frames: usize) {
    if channels == 0 || fade_frames == 0 {
        return;
    }
    let total_frames = samples.len() / channels;
    let frames = fade_frames.min(total_frames);
    for f in 0..frames {
        let gain_in = fade_gain_in(f, frames);
        let base = f * channels;
        for c in 0..channels {
            samples[base + c] = scale_i16_q15(samples[base + c], gain_in);
        }
    }
}

/// Apply a linear fade-out over the first `fade_frames` frames in-place using `i32` widening.
pub fn fade_out_i16(samples: &mut [i16], channels: usize, fade_frames: usize) {
    if channels == 0 || fade_frames == 0 {
        return;
    }
    let total_frames = samples.len() / channels;
    let frames = fade_frames.min(total_frames);
    for f in 0..frames {
        let gain_out = SCALE_ONE - fade_gain_in(f, frames);
        let base = f * channels;
        for c in 0..channels {
            samples[base + c] = scale_i16_q15(samples[base + c], gain_out);
        }
    }
}

/// Cross-fade `old_and_out` (fading out) with `new_samples` (fading in) over `fade_frames` frames
/// in-place using `i32` widening to prevent overflow or clipping.
#[cfg(test)]
pub fn crossfade_i16_in_place(
    old_and_out: &mut [i16],
    new_samples: &[i16],
    channels: usize,
    fade_frames: usize,
) {
    if channels == 0 || fade_frames == 0 {
        return;
    }
    let max_frames = (old_and_out.len() / channels).min(new_samples.len() / channels);
    let frames = fade_frames.min(max_frames);
    for f in 0..frames {
        let gain_in = fade_gain_in(f, frames);
        let base = f * channels;
        for c in 0..channels {
            let idx = base + c;
            old_and_out[idx] = crossfade_i16_q15(old_and_out[idx], new_samples[idx], gain_in);
        }
    }
}

/// Pre-allocated lock-free single-producer single-consumer ring buffer.
pub struct SpscRingBuffer<T: Copy> {
    buffer: Box<[UnsafeCell<T>]>,
    mask: usize,
    head: AtomicU64,
    tail: AtomicU64,
}

// SAFETY: Access to disjoint regions of `buffer` is synchronized by `head` and `tail`
// atomic counters with Acquire/Release ordering, and exclusive producer/consumer roles
// are enforced by `SpscProducer` and `SpscConsumer`.
unsafe impl<T: Copy + Send> Sync for SpscRingBuffer<T> {}
unsafe impl<T: Copy + Send> Send for SpscRingBuffer<T> {}

impl<T: Copy + Default> SpscRingBuffer<T> {
    pub fn new(min_capacity: usize) -> Self {
        let capacity = min_capacity.max(MIN_RING_CAPACITY).next_power_of_two();
        let buffer = (0..capacity)
            .map(|_| UnsafeCell::new(T::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buffer,
            mask: capacity - 1,
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
        }
    }
}

pub struct SpscProducer<T: Copy> {
    ring: Arc<SpscRingBuffer<T>>,
}

pub struct SpscConsumer<T: Copy> {
    ring: Arc<SpscRingBuffer<T>>,
}

pub fn spsc_channel<T: Copy + Default>(min_capacity: usize) -> (SpscProducer<T>, SpscConsumer<T>) {
    let ring = Arc::new(SpscRingBuffer::new(min_capacity));
    (
        SpscProducer {
            ring: Arc::clone(&ring),
        },
        SpscConsumer { ring },
    )
}

impl<T: Copy> SpscProducer<T> {
    #[inline]
    pub fn capacity(&self) -> usize {
        self.ring.buffer.len()
    }

    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.ring.head.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn len(&self) -> usize {
        let head = self.ring.head.load(Ordering::Relaxed);
        let tail = self.ring.tail.load(Ordering::Acquire);
        head.saturating_sub(tail) as usize
    }

    #[cfg(test)]
    #[inline]
    pub fn free_space(&self) -> usize {
        self.capacity().saturating_sub(self.len())
    }

    /// Push as many elements from `data` as fit without blocking or allocating.
    /// Returns the number of elements written.
    pub fn push_slice(&mut self, data: &[T]) -> usize {
        if data.is_empty() {
            return 0;
        }
        let head = self.ring.head.load(Ordering::Relaxed);
        let tail = self.ring.tail.load(Ordering::Acquire);
        let used = head.saturating_sub(tail) as usize;
        let free = self.capacity().saturating_sub(used);
        let to_write = data.len().min(free);
        if to_write == 0 {
            return 0;
        }

        let start_idx = (head as usize) & self.ring.mask;
        let first_len = to_write.min(self.capacity() - start_idx);
        let second_len = to_write - first_len;

        // SAFETY: Only this single producer writes to indices in `[head, head + to_write)`,
        // which are guaranteed disjoint from `[tail, head)` because `used + to_write <= capacity`.
        unsafe {
            let base = self.ring.buffer.as_ptr() as *mut T;
            std::ptr::copy_nonoverlapping(data.as_ptr(), base.add(start_idx), first_len);
            if second_len > 0 {
                std::ptr::copy_nonoverlapping(data.as_ptr().add(first_len), base, second_len);
            }
        }

        self.ring
            .head
            .store(head + to_write as u64, Ordering::Release);
        to_write
    }
}

impl<T: Copy> SpscConsumer<T> {
    #[inline]
    pub fn capacity(&self) -> usize {
        self.ring.buffer.len()
    }

    #[inline]
    pub fn read_pos(&self) -> u64 {
        self.ring.tail.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn len(&self) -> usize {
        let head = self.ring.head.load(Ordering::Acquire);
        let tail = self.ring.tail.load(Ordering::Relaxed);
        head.saturating_sub(tail) as usize
    }

    #[cfg(test)]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read a single element at `offset` from the current `tail` without advancing `tail`.
    /// Caller must ensure `offset < self.len()`.
    #[inline]
    pub fn peek_one(&self, offset: usize) -> T {
        let tail = self.ring.tail.load(Ordering::Relaxed);
        let idx = ((tail + offset as u64) as usize) & self.ring.mask;
        // SAFETY: `offset < available` guarantees this slot was published by the producer
        // with Release ordering before our Acquire load of `head` and will not be overwritten
        // until this consumer advances `tail`.
        unsafe { *self.ring.buffer.get_unchecked(idx).get() }
    }

    /// Copy up to `out.len()` elements starting at `tail + offset` without advancing `tail`.
    pub fn peek_slice(&self, offset: usize, out: &mut [T]) -> usize {
        let head = self.ring.head.load(Ordering::Acquire);
        let tail = self.ring.tail.load(Ordering::Relaxed);
        let available = head.saturating_sub(tail) as usize;
        if offset >= available || out.is_empty() {
            return 0;
        }
        let to_read = out.len().min(available - offset);
        let start_idx = ((tail + offset as u64) as usize) & self.ring.mask;
        let first_len = to_read.min(self.capacity() - start_idx);
        let second_len = to_read - first_len;

        // SAFETY: All elements in `[tail + offset, tail + offset + to_read)` are within
        // `[tail, head)`, published with Release ordering and owned by this consumer.
        unsafe {
            let base = self.ring.buffer.as_ptr() as *const T;
            std::ptr::copy_nonoverlapping(base.add(start_idx), out.as_mut_ptr(), first_len);
            if second_len > 0 {
                std::ptr::copy_nonoverlapping(base, out.as_mut_ptr().add(first_len), second_len);
            }
        }

        to_read
    }

    /// Pop up to `out.len()` elements into `out` without blocking or allocating.
    pub fn pop_slice(&mut self, out: &mut [T]) -> usize {
        let read = self.peek_slice(0, out);
        if read > 0 {
            let tail = self.ring.tail.load(Ordering::Relaxed);
            self.ring.tail.store(tail + read as u64, Ordering::Release);
        }
        read
    }

    /// Discard up to `count` elements from the front of the ring buffer.
    pub fn skip(&mut self, count: usize) -> usize {
        let head = self.ring.head.load(Ordering::Acquire);
        let tail = self.ring.tail.load(Ordering::Relaxed);
        let available = head.saturating_sub(tail) as usize;
        let to_skip = count.min(available);
        if to_skip > 0 {
            self.ring
                .tail
                .store(tail + to_skip as u64, Ordering::Release);
        }
        to_skip
    }
}

/// Shared lock-free coordination state between the receive loop (producer) and
/// the AAudio real-time callback (consumer).
pub struct PlaybackShared {
    ring: Arc<SpscRingBuffer<i16>>,
    channels: usize,
    fade_frames: usize,
    /// Monotonic sample position up to which stale samples should be faded out and discarded.
    drop_until: AtomicU64,
    /// Pending overflow skip count (in frames) for the consumer to cross-fade in-place.
    skip_frames: AtomicUsize,
    /// Set by consumer when it fades out or outputs silence; cleared by producer after pushing
    /// a faded-in recovery buffer.
    consumer_faded_out: AtomicBool,
}

impl PlaybackShared {
    pub fn new(channels: usize, fade_frames: usize, average_buffer_frames: usize) -> Arc<Self> {
        let max_target_frames = (2 * average_buffer_frames + fade_frames).max(fade_frames * 4);
        // 4x headroom ensures bursts can be buffered while the consumer executes an overflow skip.
        let min_samples = (max_target_frames * channels * 4).max(MIN_RING_CAPACITY);
        Arc::new(Self {
            ring: Arc::new(SpscRingBuffer::new(min_samples)),
            channels,
            fade_frames: fade_frames.max(1),
            drop_until: AtomicU64::new(0),
            skip_frames: AtomicUsize::new(0),
            consumer_faded_out: AtomicBool::new(true),
        })
    }

    pub fn make_consumer(self: &Arc<Self>) -> PlaybackConsumer {
        PlaybackConsumer {
            consumer: SpscConsumer {
                ring: Arc::clone(&self.ring),
            },
            shared: Arc::clone(self),
            faded_out: true,
        }
    }
}

pub struct PlaybackProducer {
    producer: SpscProducer<i16>,
    shared: Arc<PlaybackShared>,
    average_buffer_frames: usize,
    packet_scratch: Vec<i16>,
    recovery_buffer: Vec<i16>,
    in_recovery: bool,
    recovery_faded_in: bool,
}

pub struct PlaybackConsumer {
    consumer: SpscConsumer<i16>,
    shared: Arc<PlaybackShared>,
    faded_out: bool,
}

pub fn playback_channel(
    channels: usize,
    fade_frames: usize,
    average_buffer_frames: usize,
) -> (PlaybackProducer, Arc<PlaybackShared>) {
    let shared = PlaybackShared::new(channels, fade_frames, average_buffer_frames);
    let max_recovery_samples =
        (2 * average_buffer_frames + fade_frames).max(fade_frames * 2) * channels;
    let producer = PlaybackProducer {
        producer: SpscProducer {
            ring: Arc::clone(&shared.ring),
        },
        shared: Arc::clone(&shared),
        average_buffer_frames,
        packet_scratch: Vec::with_capacity(max_recovery_samples.max(4096)),
        recovery_buffer: Vec::with_capacity(max_recovery_samples * 2),
        in_recovery: true,
        recovery_faded_in: false,
    };
    (producer, shared)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngestEvent {
    Normal,
    PacketLoss,
    Recovered,
    Overflow { buffered_frames: usize },
}

impl PlaybackProducer {
    #[inline]
    pub fn buffered_frames(&self) -> usize {
        self.producer.len() / self.shared.channels
    }

    #[cfg(test)]
    pub fn scratch_capacities(&self) -> (usize, usize) {
        (
            self.packet_scratch.capacity(),
            self.recovery_buffer.capacity(),
        )
    }

    fn request_drop_until_current_head(&self) {
        let head = self.producer.write_pos();
        self.shared.drop_until.store(head, Ordering::Release);
        self.shared.skip_frames.store(0, Ordering::Release);
    }

    fn trim_recovery_buffer_if_overflowing(&mut self) {
        let channels = self.shared.channels;
        let fade_frames = self.shared.fade_frames;
        let total_frames = self.recovery_buffer.len() / channels;
        let overflow_limit = 2 * self.average_buffer_frames + fade_frames;
        if total_frames <= overflow_limit {
            return;
        }
        let target_frames = self.average_buffer_frames.max(fade_frames);
        let excess_frames = total_frames - target_frames;
        let cf_frames = fade_frames.min(target_frames);
        for f in 0..cf_frames {
            let gain_in = fade_gain_in(f, cf_frames);
            for c in 0..channels {
                let old_idx = f * channels + c;
                let new_idx = (excess_frames + f) * channels + c;
                self.recovery_buffer[old_idx] = crossfade_i16_q15(
                    self.recovery_buffer[old_idx],
                    self.recovery_buffer[new_idx],
                    gain_in,
                );
            }
        }
        let copy_start = (excess_frames + cf_frames) * channels;
        let copy_end = total_frames * channels;
        self.recovery_buffer
            .copy_within(copy_start..copy_end, cf_frames * channels);
        self.recovery_buffer.truncate(target_frames * channels);
    }

    /// Decode an incoming native-endian PCM_I16 network packet into pre-allocated scratch buffers,
    /// handling packet loss, underflow recovery fade-in, and overflow cross-fade signaling.
    pub fn ingest_packet(&mut self, packet_bytes: &[u8], had_packet_loss: bool) -> IngestEvent {
        let channels = self.shared.channels;
        let fade_frames = self.shared.fade_frames;

        self.packet_scratch.clear();
        for &chunk in packet_bytes.as_chunks::<2>().0 {
            self.packet_scratch.push(i16::from_ne_bytes(chunk));
        }
        // Keep complete frames only.
        let aligned_len = (self.packet_scratch.len() / channels) * channels;
        self.packet_scratch.truncate(aligned_len);

        let mut event = IngestEvent::Normal;

        if had_packet_loss {
            self.request_drop_until_current_head();
            self.recovery_buffer.clear();
            self.in_recovery = true;
            self.recovery_faded_in = false;
            event = IngestEvent::PacketLoss;
        } else if !self.in_recovery && self.shared.consumer_faded_out.load(Ordering::Acquire) {
            self.request_drop_until_current_head();
            self.recovery_buffer.clear();
            self.in_recovery = true;
            self.recovery_faded_in = false;
        }

        if self.in_recovery {
            self.recovery_buffer.extend_from_slice(&self.packet_scratch);
            self.trim_recovery_buffer_if_overflowing();

            let recovery_frames = self.recovery_buffer.len() / channels;
            if self.recovery_faded_in || recovery_frames >= self.average_buffer_frames + fade_frames
            {
                if !self.recovery_faded_in {
                    fade_in_i16(&mut self.recovery_buffer, channels, fade_frames);
                    self.recovery_faded_in = true;
                    // Clear consumer_faded_out BEFORE publishing fresh audio to the ring so a
                    // subsequent underflow by the consumer can never be clobbered by this store.
                    self.shared
                        .consumer_faded_out
                        .store(false, Ordering::Release);
                }
                let written = self.producer.push_slice(&self.recovery_buffer);
                if written < self.recovery_buffer.len() {
                    // Ring buffer is temporarily full; keep remaining samples for next cycle.
                    self.recovery_buffer.drain(..written);
                } else {
                    self.recovery_buffer.clear();
                    self.in_recovery = false;
                    self.recovery_faded_in = false;
                    event = IngestEvent::Recovered;
                }
            }
            return event;
        }

        let written = self.producer.push_slice(&self.packet_scratch);
        if written < self.packet_scratch.len() {
            // Extreme stall where consumer stopped draining: drop excess without blocking.
            self.request_drop_until_current_head();
            self.recovery_buffer.clear();
            self.in_recovery = true;
            self.recovery_faded_in = false;
            return IngestEvent::Overflow {
                buffered_frames: self.buffered_frames(),
            };
        }

        let buffered_frames = self.buffered_frames();
        if buffered_frames > 2 * self.average_buffer_frames + fade_frames {
            let excess_frames = buffered_frames - self.average_buffer_frames;
            // Only schedule a skip if one is not already pending.
            let _ = self.shared.skip_frames.compare_exchange(
                0,
                excess_frames,
                Ordering::Release,
                Ordering::Relaxed,
            );
            event = IngestEvent::Overflow { buffered_frames };
        }

        event
    }
}

impl PlaybackConsumer {
    #[inline]
    fn mark_faded_out(&mut self) {
        if !self.faded_out {
            self.faded_out = true;
            self.shared
                .consumer_faded_out
                .store(true, Ordering::Release);
        }
    }

    /// Render `out_frames` of interleaved `i16` PCM directly in-place with zero heap allocations
    /// and zero locks.
    pub fn render_i16(&mut self, out_frames: &mut [i16]) {
        let channels = self.shared.channels;
        if channels == 0 || out_frames.is_empty() {
            return;
        }
        let requested_frames = out_frames.len() / channels;
        let requested_samples = requested_frames * channels;
        let out = &mut out_frames[..requested_samples];

        // 1. Handle producer-requested drop (packet loss or underflow recovery).
        let drop_target = self.shared.drop_until.load(Ordering::Acquire);
        let read_pos = self.consumer.read_pos();
        if read_pos < drop_target {
            let stale_samples = (drop_target - read_pos) as usize;
            let available_samples = self.consumer.len();
            let stale_available = stale_samples.min(available_samples);
            let stale_frames = stale_available / channels;

            if !self.faded_out && stale_frames > 0 {
                let fade_count = requested_frames.min(stale_frames);
                let fade_samples = fade_count * channels;
                self.consumer.pop_slice(&mut out[..fade_samples]);
                fade_out_i16(&mut out[..fade_samples], channels, fade_count);
                out[fade_samples..].fill(0);

                // Discard any remaining stale samples up to `drop_target`.
                let remaining_stale = stale_available.saturating_sub(fade_samples);
                if remaining_stale > 0 {
                    self.consumer.skip(remaining_stale);
                }
                self.mark_faded_out();
                return;
            } else {
                // Already faded out: silently discard stale samples and continue to check
                // if fresh recovery audio is already queued after `drop_target`.
                if stale_available > 0 {
                    self.consumer.skip(stale_available);
                }
            }
        }

        // 2. Handle producer-requested overflow cross-fade skip in-place.
        let available_frames = self.consumer.len() / channels;
        let skip_frames = self.shared.skip_frames.swap(0, Ordering::AcqRel);
        if skip_frames > 0 && available_frames >= skip_frames + requested_frames {
            let cf_frames = self.shared.fade_frames.min(requested_frames);
            let skip_samples = skip_frames * channels;

            // Cross-fade outgoing samples at [0..cf_frames] with incoming samples at
            // [skip_frames..skip_frames + cf_frames].
            for f in 0..cf_frames {
                let gain_in = fade_gain_in(f, cf_frames);
                let base = f * channels;
                for c in 0..channels {
                    let old_s = self.consumer.peek_one(base + c);
                    let new_s = self.consumer.peek_one(skip_samples + base + c);
                    out[base + c] = crossfade_i16_q15(old_s, new_s, gain_in);
                }
            }

            // Copy remaining frames from the post-skip stream.
            if requested_frames > cf_frames {
                let rem_offset = skip_samples + cf_frames * channels;
                let rem_out = &mut out[cf_frames * channels..];
                self.consumer.peek_slice(rem_offset, rem_out);
            }

            self.consumer.skip(skip_samples + requested_samples);
            self.faded_out = false;
            return;
        }

        // 3. Normal playback or graceful underflow fade-out.
        if available_frames >= requested_frames {
            self.consumer.pop_slice(out);
            let remaining_frames = available_frames - requested_frames;
            if remaining_frames < self.shared.fade_frames {
                // Remaining headroom is shorter than one fade window: fade out the tail smoothly.
                let fade_count = self.shared.fade_frames.min(requested_frames);
                let fade_start = (requested_frames - fade_count) * channels;
                fade_out_i16(&mut out[fade_start..], channels, fade_count);
                self.mark_faded_out();
            } else {
                self.faded_out = false;
            }
        } else if !self.faded_out && available_frames > 0 {
            let avail_samples = available_frames * channels;
            self.consumer.pop_slice(&mut out[..avail_samples]);
            fade_out_i16(&mut out[..avail_samples], channels, available_frames);
            out[avail_samples..].fill(0);
            self.mark_faded_out();
        } else {
            out.fill(0);
            self.mark_faded_out();
        }
    }

    /// Fallback renderer for devices that reject `PCM_I16` and require `PCM_Float`.
    /// Reads directly from the lock-free `i16` ring buffer and converts to `f32` in-place
    /// with zero heap allocations and zero locks.
    pub fn render_f32(&mut self, out_frames: &mut [f32]) {
        let channels = self.shared.channels;
        if channels == 0 || out_frames.is_empty() {
            return;
        }
        let requested_frames = out_frames.len() / channels;
        let requested_samples = requested_frames * channels;
        let out = &mut out_frames[..requested_samples];

        // 1. Handle producer-requested drop.
        let drop_target = self.shared.drop_until.load(Ordering::Acquire);
        let read_pos = self.consumer.read_pos();
        if read_pos < drop_target {
            let stale_samples = (drop_target - read_pos) as usize;
            let available_samples = self.consumer.len();
            let stale_available = stale_samples.min(available_samples);
            let stale_frames = stale_available / channels;

            if !self.faded_out && stale_frames > 0 {
                let fade_count = requested_frames.min(stale_frames);
                for f in 0..fade_count {
                    let gain_out = SCALE_ONE - fade_gain_in(f, fade_count);
                    let base = f * channels;
                    for c in 0..channels {
                        let s = scale_i16_q15(self.consumer.peek_one(base + c), gain_out);
                        out[base + c] = i16_to_f32_sample(s);
                    }
                }
                out[fade_count * channels..].fill(0.0);
                self.consumer.skip(stale_available);
                self.mark_faded_out();
                return;
            } else if stale_available > 0 {
                self.consumer.skip(stale_available);
            }
        }

        // 2. Handle producer-requested overflow cross-fade skip.
        let available_frames = self.consumer.len() / channels;
        let skip_frames = self.shared.skip_frames.swap(0, Ordering::AcqRel);
        if skip_frames > 0 && available_frames >= skip_frames + requested_frames {
            let cf_frames = self.shared.fade_frames.min(requested_frames);
            let skip_samples = skip_frames * channels;

            for f in 0..cf_frames {
                let gain_in = fade_gain_in(f, cf_frames);
                let base = f * channels;
                for c in 0..channels {
                    let old_s = self.consumer.peek_one(base + c);
                    let new_s = self.consumer.peek_one(skip_samples + base + c);
                    out[base + c] = i16_to_f32_sample(crossfade_i16_q15(old_s, new_s, gain_in));
                }
            }
            for (offset, slot) in out[(cf_frames * channels)..].iter_mut().enumerate() {
                let idx = cf_frames * channels + offset;
                *slot = i16_to_f32_sample(self.consumer.peek_one(skip_samples + idx));
            }
            self.consumer.skip(skip_samples + requested_samples);
            self.faded_out = false;
            return;
        }

        // 3. Normal playback or graceful underflow fade-out.
        if available_frames >= requested_frames {
            let remaining_frames = available_frames - requested_frames;
            if remaining_frames < self.shared.fade_frames {
                let fade_count = self.shared.fade_frames.min(requested_frames);
                let fade_start_frame = requested_frames - fade_count;
                for f in 0..fade_start_frame {
                    let base = f * channels;
                    for c in 0..channels {
                        out[base + c] = i16_to_f32_sample(self.consumer.peek_one(base + c));
                    }
                }
                for f in 0..fade_count {
                    let gain_out = SCALE_ONE - fade_gain_in(f, fade_count);
                    let base = (fade_start_frame + f) * channels;
                    for c in 0..channels {
                        let s = scale_i16_q15(self.consumer.peek_one(base + c), gain_out);
                        out[base + c] = i16_to_f32_sample(s);
                    }
                }
                self.consumer.skip(requested_samples);
                self.mark_faded_out();
            } else {
                for (idx, slot) in out.iter_mut().enumerate() {
                    *slot = i16_to_f32_sample(self.consumer.peek_one(idx));
                }
                self.consumer.skip(requested_samples);
                self.faded_out = false;
            }
        } else if !self.faded_out && available_frames > 0 {
            for f in 0..available_frames {
                let gain_out = SCALE_ONE - fade_gain_in(f, available_frames);
                let base = f * channels;
                for c in 0..channels {
                    let s = scale_i16_q15(self.consumer.peek_one(base + c), gain_out);
                    out[base + c] = i16_to_f32_sample(s);
                }
            }
            out[available_frames * channels..].fill(0.0);
            self.consumer.skip(available_frames * channels);
            self.mark_faded_out();
        } else {
            out.fill(0.0);
            self.mark_faded_out();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_samples(samples: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_ne_bytes());
        }
        bytes
    }

    #[test]
    fn spsc_ring_buffer_wrap_around_preserves_order() {
        let (mut prod, mut cons) = spsc_channel::<i16>(MIN_RING_CAPACITY);
        assert_eq!(prod.capacity(), MIN_RING_CAPACITY);

        let mut next_write: i32 = 0;
        let mut next_read: i32 = 0;
        let mut write_buf = [0i16; 300];
        let mut read_buf = [0i16; 300];

        // Push and pop across > 10 full buffer wrap-arounds.
        for _ in 0..40 {
            for slot in &mut write_buf {
                *slot = (next_write % 30_000) as i16;
                next_write += 1;
            }
            let written = prod.push_slice(&write_buf);
            assert_eq!(written, write_buf.len());

            let popped = cons.pop_slice(&mut read_buf);
            assert_eq!(popped, read_buf.len());
            for &sample in &read_buf {
                assert_eq!(sample, (next_read % 30_000) as i16);
                next_read += 1;
            }
        }
        assert!(cons.is_empty());
    }

    #[test]
    fn spsc_ring_buffer_respects_full_boundary() {
        let (mut prod, mut cons) = spsc_channel::<u8>(MIN_RING_CAPACITY);
        let data = vec![0xABu8; MIN_RING_CAPACITY + 128];
        let written = prod.push_slice(&data);
        assert_eq!(written, MIN_RING_CAPACITY);
        assert_eq!(prod.free_space(), 0);

        let mut out = vec![0u8; 256];
        assert_eq!(cons.pop_slice(&mut out), 256);
        assert!(out.iter().all(|&b| b == 0xAB));
        assert_eq!(prod.free_space(), 256);
    }

    #[test]
    fn fade_out_on_underflow_and_silence_afterward() {
        let channels = 2;
        let fade_frames = 10;
        let avg_frames = 20;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        // Feed enough frames to complete initial recovery (avg + fade = 30 frames).
        let packet = encode_samples(&vec![20_000i16; 35 * channels]);
        assert_eq!(prod.ingest_packet(&packet, false), IngestEvent::Recovered);

        // First callback: 10 frames (25 remaining >= 10, so plays normally after fade-in).
        let mut out1 = vec![0i16; 10 * channels];
        cons.render_i16(&mut out1);
        // Recovery started with fade-in, so first frame is 0 and last frame is near 20_000.
        assert_eq!(out1[0], 0);
        assert!(out1[9 * channels] > 15_000);

        // Second callback: 16 frames (9 remaining < fade_frames=10 -> triggers tail fade-out!).
        let mut out2 = vec![0i16; 16 * channels];
        cons.render_i16(&mut out2);
        assert_eq!(out2[0], 20_000);
        // Monotonically decreasing amplitude across the fade-out tail.
        for f in 1..16 {
            assert!(
                out2[f * channels] <= out2[(f - 1) * channels],
                "expected monotonic fade-out at frame {f}: {} > {}",
                out2[f * channels],
                out2[(f - 1) * channels]
            );
        }
        assert!(out2[15 * channels] < 3_000);

        // Third callback: underflow -> already faded out, so outputs pure silence.
        let mut out3 = vec![123i16; 16 * channels];
        cons.render_i16(&mut out3);
        assert!(out3.iter().all(|&s| s == 0));
    }

    #[test]
    fn large_burst_does_not_prematurely_fade_out_when_fade_headroom_remains() {
        let channels = 2;
        let fade_frames = 480;
        let avg_frames = 2400;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        // Recovery fills 2880 frames (50 ms + 10 ms fade).
        let pkt = encode_samples(&vec![12_000i16; 2880 * channels]);
        assert_eq!(prod.ingest_packet(&pkt, false), IngestEvent::Recovered);

        // A 40 ms mixer callback (1920 frames) leaves 960 >= 480 frames: must NOT fade out!
        let mut out = vec![0i16; 1920 * channels];
        cons.render_i16(&mut out);
        assert_eq!(out[1919 * channels], 12_000);
        assert!(!shared.consumer_faded_out.load(Ordering::Acquire));
    }

    #[test]
    fn repeated_silence_callbacks_do_not_clobber_recovery_flag() {
        let channels = 2;
        let fade_frames = 8;
        let avg_frames = 16;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        // Initial silence callbacks mark consumer_faded_out once.
        let mut out = vec![0i16; 8 * channels];
        cons.render_i16(&mut out);
        assert!(shared.consumer_faded_out.load(Ordering::Acquire));

        // Simulate producer clearing consumer_faded_out right before publishing recovery audio.
        shared.consumer_faded_out.store(false, Ordering::Release);
        // Another silence callback while already faded_out must NOT clobber false back to true.
        cons.render_i16(&mut out);
        assert!(!shared.consumer_faded_out.load(Ordering::Acquire));

        // Recovery succeeds and next packet continues normally without re-entering recovery.
        let pkt = encode_samples(&vec![10_000i16; 24 * channels]);
        assert_eq!(prod.ingest_packet(&pkt, false), IngestEvent::Recovered);
        let steady = encode_samples(&vec![10_000i16; 8 * channels]);
        assert_eq!(prod.ingest_packet(&steady, false), IngestEvent::Normal);
    }

    #[test]
    fn fade_in_on_recovery_after_packet_loss() {
        let channels = 2;
        let fade_frames = 8;
        let avg_frames = 16;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        // Prime steady-state stream with +16_000.
        let prime = encode_samples(&vec![16_000i16; 32 * channels]);
        assert_eq!(prod.ingest_packet(&prime, false), IngestEvent::Recovered);

        let mut out = vec![0i16; 8 * channels];
        cons.render_i16(&mut out); // plays initial fade-in
        cons.render_i16(&mut out); // plays steady +16_000
        assert_eq!(out[0], 16_000);

        // Packet loss arrives with new signal -16_000.
        let loss_pkt = encode_samples(&vec![-16_000i16; 12 * channels]);
        assert_eq!(prod.ingest_packet(&loss_pkt, true), IngestEvent::PacketLoss);

        // Consumer should fade out remaining stale +16_000 and discard the rest.
        cons.render_i16(&mut out);
        assert_eq!(out[0], 16_000);
        assert!(out[7 * channels] < 3_000);

        // Feed another packet to finish recovery (12 + 16 = 28 >= 24).
        let rec_pkt = encode_samples(&vec![-16_000i16; 16 * channels]);
        assert_eq!(prod.ingest_packet(&rec_pkt, false), IngestEvent::Recovered);

        // Next callback should play the new -16_000 signal with a smooth fade-in from 0.
        cons.render_i16(&mut out);
        assert_eq!(out[0], 0);
        for f in 1..8 {
            assert!(
                out[f * channels] <= out[(f - 1) * channels],
                "expected negative fade-in ramp at frame {f}"
            );
        }
        assert!(out[7 * channels] < -12_000);
    }

    #[test]
    fn overflow_crossfade_avoids_clipping_at_i16_extremes() {
        let channels = 2;
        let fade_frames = 8;
        let avg_frames = 16;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        // Start with i16::MAX.
        let pkt_max = encode_samples(&vec![i16::MAX; 30 * channels]);
        assert_eq!(prod.ingest_packet(&pkt_max, false), IngestEvent::Recovered);

        // Advance past the initial fade-in.
        let mut out = vec![0i16; 8 * channels];
        cons.render_i16(&mut out);

        // Push a burst of i16::MIN to trigger overflow (> 2*16 + 8 = 40 frames).
        let pkt_min = encode_samples(&vec![i16::MIN; 40 * channels]);
        assert!(matches!(
            prod.ingest_packet(&pkt_min, false),
            IngestEvent::Overflow { .. }
        ));

        // Consumer executes in-place cross-fade from i16::MAX to i16::MIN.
        cons.render_i16(&mut out);
        // Frame 0 is purely outgoing (i16::MAX), later frames move monotonically toward i16::MIN.
        assert_eq!(out[0], i16::MAX);
        for f in 1..8 {
            assert!(
                out[f * channels] < out[(f - 1) * channels],
                "expected monotonic crossfade from MAX to MIN at frame {f}: {} vs {}",
                out[f * channels],
                out[(f - 1) * channels]
            );
        }
        assert!(out[7 * channels] < -20_000);

        // Also directly test crossfade math at exact extremes (MIN/MIN and MAX/MAX).
        let mut extreme_min = vec![i16::MIN; 8 * channels];
        let new_min = vec![i16::MIN; 8 * channels];
        crossfade_i16_in_place(&mut extreme_min, &new_min, channels, 8);
        assert!(extreme_min.iter().all(|&s| s == i16::MIN));

        let mut extreme_max = vec![i16::MAX; 8 * channels];
        let new_max = vec![i16::MAX; 8 * channels];
        crossfade_i16_in_place(&mut extreme_max, &new_max, channels, 8);
        assert!(extreme_max.iter().all(|&s| s == i16::MAX));
    }

    #[test]
    fn pcm_float_fallback_renders_from_i16_ring_without_allocating() {
        let channels = 2;
        let fade_frames = 4;
        let avg_frames = 8;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        let pkt = encode_samples(&vec![16_384i16; 20 * channels]);
        assert_eq!(prod.ingest_packet(&pkt, false), IngestEvent::Recovered);

        let mut out = vec![0.0f32; 4 * channels];
        cons.render_f32(&mut out); // initial fade-in
        assert_eq!(out[0], 0.0);

        cons.render_f32(&mut out); // steady 16384 / 32768 = 0.5
        for &s in &out {
            assert!((s - 0.5).abs() < 1e-5, "expected ~0.5, got {s}");
        }
    }

    #[test]
    fn steady_state_ingest_reuses_preallocated_scratch_buffers() {
        let channels = 2;
        let fade_frames = 480;
        let avg_frames = 2400;
        let (mut prod, shared) = playback_channel(channels, fade_frames, avg_frames);
        let mut cons = shared.make_consumer();

        let initial_caps = prod.scratch_capacities();
        let pkt = encode_samples(&vec![1000i16; 480 * channels]);
        let mut out = vec![0i16; 480 * channels];

        for i in 0..50 {
            prod.ingest_packet(&pkt, i == 25);
            cons.render_i16(&mut out);
        }

        assert_eq!(prod.scratch_capacities(), initial_caps);
    }

    #[test]
    fn performance_mode_selection_respects_buffering_headroom() {
        let low = AudioBufferingConfig {
            average_buffering_ms: 15,
            batch_ms: 5,
        };
        let default_50ms = AudioBufferingConfig {
            average_buffering_ms: 50,
            batch_ms: 10,
        };
        let high = AudioBufferingConfig {
            average_buffering_ms: 100,
            batch_ms: 10,
        };

        assert_eq!(
            select_output_performance_mode(&low),
            OutputPerformanceMode::LowLatency
        );
        assert_eq!(
            select_output_performance_mode(&default_50ms),
            OutputPerformanceMode::None
        );
        assert_eq!(
            select_output_performance_mode(&high),
            OutputPerformanceMode::None
        );
    }
}

use crate::{
    audio_buffer::{
        IngestEvent, OutputPerformanceMode, PlaybackShared, playback_channel,
        select_output_performance_mode, spsc_channel,
    },
    connection::AudioLoopError,
};
use alvr_common::{ConnectionError, info, parking_lot::Mutex, warn};
use alvr_session::AudioBufferingConfig;
use alvr_sockets::{StreamReceiver, StreamSender};
use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError, AudioFormat, AudioInputPreset,
    AudioPerformanceMode, AudioSharingMode, AudioStream, AudioStreamBuilder,
};
use std::{mem, slice, sync::Arc, thread, time::Duration};

const DEFAULT_INPUT_SAMPLE_RATE: u32 = 48_000;
const INPUT_RING_DURATION_MS: usize = 200;
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const RECEIVE_TIMEOUT: Duration = Duration::from_millis(500);

fn to_aaudio_performance_mode(mode: OutputPerformanceMode) -> AudioPerformanceMode {
    match mode {
        OutputPerformanceMode::LowLatency => AudioPerformanceMode::LowLatency,
        OutputPerformanceMode::None => AudioPerformanceMode::None,
    }
}

fn classify_aaudio_error(context: &str, err: AudioError) -> AudioLoopError {
    match err {
        AudioError::InvalidFormat
        | AudioError::InvalidRate
        | AudioError::IllegalArgument
        | AudioError::Unimplemented => AudioLoopError::Fatal(format!("{context}: {err}")),
        _ => AudioLoopError::Retryable(format!("{context}: {err}")),
    }
}

/// Probe the native AAudio input sample rate once without initializing `cpal`/Oboe.
/// Falls back to 48 kHz if the device or permissions prevent opening an input stream.
pub fn probe_input_sample_rate() -> u32 {
    let stream_res = AudioStreamBuilder::new().and_then(|builder| {
        builder
            .direction(AudioDirection::Input)
            .channel_count(1)
            .format(AudioFormat::PCM_I16)
            .input_preset(AudioInputPreset::VoiceCommunication)
            .sharing_mode(AudioSharingMode::Shared)
            .open_stream()
    });

    match stream_res {
        Ok(stream) => {
            let rate = stream.sample_rate();
            if rate >= 8_000 {
                info!("Probed native AAudio input sample rate: {rate} Hz");
                rate as u32
            } else {
                warn!(
                    "AAudio input probe returned invalid sample rate {rate}, falling back to {DEFAULT_INPUT_SAMPLE_RATE} Hz"
                );
                DEFAULT_INPUT_SAMPLE_RATE
            }
        }
        Err(e) => {
            warn!(
                "Failed to probe AAudio input sample rate ({e}), falling back to {DEFAULT_INPUT_SAMPLE_RATE} Hz"
            );
            DEFAULT_INPUT_SAMPLE_RATE
        }
    }
}

#[allow(unused_variables)]
pub fn record_audio_blocking(
    is_running: Arc<dyn Fn() -> bool + Send + Sync>,
    mut sender: StreamSender<()>,
    sample_rate: u32,
    channels_count: u16,
    mute: bool,
) -> Result<(), AudioLoopError> {
    assert_eq!(
        channels_count, 1,
        "This code only supports mono microphone input"
    );

    if sample_rate < 8_000 {
        return Err(AudioLoopError::Fatal(format!(
            "Invalid microphone sample rate: {sample_rate}"
        )));
    }

    if !alvr_system_info::has_permission(alvr_system_info::MICROPHONE_PERMISSION) {
        return Err(AudioLoopError::Fatal(
            "Missing Android RECORD_AUDIO permission".to_owned(),
        ));
    }

    let error = Arc::new(Mutex::new(None::<AudioError>));

    let ring_capacity_bytes =
        (sample_rate as usize * INPUT_RING_DURATION_MS / 1000) * mem::size_of::<i16>();
    let (mut ring_producer, mut ring_consumer) = spsc_channel::<u8>(ring_capacity_bytes);

    let stream = AudioStreamBuilder::new()
        .map_err(|e| classify_aaudio_error("Failed to create AAudio input builder", e))?
        .direction(AudioDirection::Input)
        .channel_count(1)
        .sample_rate(sample_rate as _)
        .format(AudioFormat::PCM_I16)
        .input_preset(AudioInputPreset::VoiceCommunication)
        .performance_mode(AudioPerformanceMode::LowLatency)
        .sharing_mode(AudioSharingMode::Shared)
        .data_callback(Box::new(move |_, data_ptr, frames_count| {
            if frames_count > 0 {
                let buffer_size = frames_count as usize * mem::size_of::<i16>();
                let sample_bytes =
                    unsafe { slice::from_raw_parts(data_ptr as *const u8, buffer_size) };
                // Lock-free, non-blocking copy into pre-allocated ring buffer.
                ring_producer.push_slice(sample_bytes);
            }

            AudioCallbackResult::Continue
        }))
        .error_callback({
            let error = Arc::clone(&error);
            Box::new(move |_, e| *error.lock() = Some(e))
        })
        .open_stream()
        .map_err(|e| classify_aaudio_error("Failed to open AAudio input stream", e))?;

    // If configuration changed, the stream must be restarted
    if stream.channel_count() != 1
        || stream.sample_rate() != sample_rate as i32
        || stream.format() != AudioFormat::PCM_I16
    {
        return Err(AudioLoopError::ConfigMismatch(format!(
            "Invalid microphone audio configuration (channels={}, rate={}, format={:?})",
            stream.channel_count(),
            stream.sample_rate(),
            stream.format()
        )));
    }

    stream
        .request_start()
        .map_err(|e| classify_aaudio_error("Failed to start AAudio input stream", e))?;

    let chunk_bytes = ((sample_rate as usize / 100).max(64)) * mem::size_of::<i16>();
    let mut send_buffer = vec![0u8; chunk_bytes];

    while is_running() && error.lock().is_none() {
        let available = ring_consumer.len();
        // Keep transfers aligned to 16-bit PCM sample boundaries.
        let aligned_to_read =
            (available.min(send_buffer.len()) / mem::size_of::<i16>()) * mem::size_of::<i16>();
        if aligned_to_read > 0 {
            let read = ring_consumer.pop_slice(&mut send_buffer[..aligned_to_read]);
            if read > 0 {
                sender
                    .send_header_with_payload(&(), &send_buffer[..read])
                    .ok();
            }
        } else {
            thread::sleep(INPUT_POLL_INTERVAL);
        }
    }

    // Note: request_stop() is asynchronous, and must be called always, even on error
    let stop_res = stream.request_stop();

    if let Some(e) = *error.lock() {
        return Err(classify_aaudio_error("AAudio input stream error", e));
    }

    stop_res.map_err(|e| classify_aaudio_error("Failed to stop AAudio input stream", e))?;

    Ok(())
}

fn open_output_stream(
    shared: Arc<PlaybackShared>,
    error: Arc<Mutex<Option<AudioError>>>,
    sample_rate: u32,
    performance_mode: AudioPerformanceMode,
    format: AudioFormat,
) -> Result<AudioStream, AudioLoopError> {
    let mut consumer = shared.make_consumer();

    let builder = AudioStreamBuilder::new()
        .map_err(|e| classify_aaudio_error("Failed to create AAudio output builder", e))?
        .direction(AudioDirection::Output)
        .channel_count(2)
        .sample_rate(sample_rate as _)
        .format(format)
        .performance_mode(performance_mode)
        .sharing_mode(AudioSharingMode::Shared)
        .data_callback(match format {
            AudioFormat::PCM_I16 => Box::new(move |_, data_ptr, frames_count| {
                if frames_count > 0 {
                    let out_frames = unsafe {
                        slice::from_raw_parts_mut(data_ptr as *mut i16, frames_count as usize * 2)
                    };
                    consumer.render_i16(out_frames);
                }
                AudioCallbackResult::Continue
            }),
            AudioFormat::PCM_Float => Box::new(move |_, data_ptr, frames_count| {
                if frames_count > 0 {
                    let out_frames = unsafe {
                        slice::from_raw_parts_mut(data_ptr as *mut f32, frames_count as usize * 2)
                    };
                    consumer.render_f32(out_frames);
                }
                AudioCallbackResult::Continue
            }),
            other => {
                return Err(AudioLoopError::Fatal(format!(
                    "Unsupported requested AAudio output format: {other:?}"
                )));
            }
        })
        .error_callback(Box::new(move |_, e| *error.lock() = Some(e)));

    let stream = builder
        .open_stream()
        .map_err(|e| classify_aaudio_error("Failed to open AAudio output stream", e))?;

    // If configuration changed, the stream must be restarted
    if stream.channel_count() != 2
        || stream.sample_rate() != sample_rate as i32
        || stream.format() != format
    {
        return Err(AudioLoopError::ConfigMismatch(format!(
            "Invalid audio configuration (channels={}, rate={}, format={:?})",
            stream.channel_count(),
            stream.sample_rate(),
            stream.format()
        )));
    }

    Ok(stream)
}

pub fn play_audio_loop(
    is_running: impl Fn() -> bool,
    channels_count: u16,
    sample_rate: u32,
    config: AudioBufferingConfig,
    receiver: &mut StreamReceiver<()>,
) -> Result<(), AudioLoopError> {
    assert_eq!(channels_count, 2, "This code only supports stereo output");

    // the client sends invalid sample rates sometimes, and we crash if we try and use one
    // (batch_frames_count ends up zero and the audio callback gets confused)
    if sample_rate < 8_000 {
        return Err(AudioLoopError::Fatal(format!(
            "Invalid audio sample rate: {sample_rate}"
        )));
    }

    let fade_frames_count = (sample_rate as usize * config.batch_ms as usize / 1000).max(1);
    let average_buffer_frames_count =
        sample_rate as usize * config.average_buffering_ms as usize / 1000;

    let (mut producer, shared) =
        playback_channel(2, fade_frames_count, average_buffer_frames_count);
    let error = Arc::new(Mutex::new(None::<AudioError>));

    let perf_mode = to_aaudio_performance_mode(select_output_performance_mode(&config));

    let stream = match open_output_stream(
        Arc::clone(&shared),
        Arc::clone(&error),
        sample_rate,
        perf_mode,
        AudioFormat::PCM_I16,
    ) {
        Ok(stream) => stream,
        Err(e) => {
            warn!("Failed to open PCM_I16 AAudio output stream ({e}), falling back to PCM_Float");
            open_output_stream(
                Arc::clone(&shared),
                Arc::clone(&error),
                sample_rate,
                perf_mode,
                AudioFormat::PCM_Float,
            )?
        }
    };

    info!(
        "Opened AAudio output stream: format={:?}, rate={}Hz, perf_mode={:?}, frames_per_burst={}, buffer_capacity={}",
        stream.format(),
        stream.sample_rate(),
        stream.performance_mode(),
        stream.frames_per_burst(),
        stream.buffer_capacity_in_frames()
    );

    stream
        .request_start()
        .map_err(|e| classify_aaudio_error("Failed to start AAudio output stream", e))?;

    while is_running() && error.lock().is_none() {
        let data = match receiver.recv(RECEIVE_TIMEOUT) {
            Ok(data) => data,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(_)) => break,
        };
        let Ok((_, packet)) = data.get() else {
            break;
        };

        match producer.ingest_packet(packet, data.had_packet_loss()) {
            IngestEvent::Normal => {}
            IngestEvent::PacketLoss => info!("Audio packet loss!"),
            IngestEvent::Recovered => info!("Audio recovered"),
            IngestEvent::Overflow { buffered_frames } => {
                info!("Audio buffer overflow! size: {buffered_frames}");
            }
        }
    }

    // Note: request_stop() is asynchronous, and must be called always, even on error
    let stop_res = stream.request_stop();

    if let Some(e) = *error.lock() {
        return Err(classify_aaudio_error("AAudio output stream error", e));
    }

    stop_res.map_err(|e| classify_aaudio_error("Failed to stop AAudio output stream", e))?;

    Ok(())
}

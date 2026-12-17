use super::super::{DecoderCommand, DecoderMessage, DecoderResponse, ThreadEvent};
use super::consts::send_or_interrupt;
use super::decoder_state::DecoderState;
use super::hal_input_guard_trip::guard_hal_input_block;
#[cfg(any(test, all(target_os = "macos", feature = "hal")))]
use super::misc::frames_to_sample_count;
use super::sample_queue::SampleQueue;
use super::types::run_decoder_thread;
use crate::DsdOutputMode;
use crate::decoder::{AudioSpec, DecodedAudio};

use std::path::PathBuf;
use std::time::Duration;

#[test]
fn cancelled_play_attempt_flushes_without_opening_source() {
    let (message_tx, message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(4);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, _async_error_rx) = crossbeam::channel::unbounded();
    let cancelled_through = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    command_tx
        .send(DecoderCommand::Play(
            crate::AudioSource::File("/missing-cancelled-source.wav".into()),
            1,
        ))
        .unwrap();
    command_tx.send(DecoderCommand::Shutdown).unwrap();

    run_decoder_thread(
        message_tx,
        command_rx,
        response_tx,
        event_tx,
        48_000,
        1024,
        recycle_rx,
        DsdOutputMode::Disabled,
        async_error_tx,
        cancelled_through,
    )
    .unwrap();
    assert!(matches!(
        response_rx.try_recv(),
        Ok(DecoderResponse::Error(_))
    ));
    // Must still emit Flush so the manager's flushes_sent counter stays in lockstep.
    assert!(matches!(message_rx.try_recv(), Ok(DecoderMessage::Flush)));
    assert!(message_rx.try_recv().is_err());
}

/// Channel barrier deadline. Ordering comes from the receipts themselves;
/// this only bounds how long a genuinely stuck decoder may take before the
/// test fails loud. Keep it generous: shared/loaded machines can starve a
/// test thread for over a second, which used to false-fail these barriers.
const BARRIER_DEADLINE: Duration = Duration::from_secs(10);

/// Decoder thread exit deadline (same scheduling rationale as
/// [`BARRIER_DEADLINE`]); the thread exits promptly once scheduled.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

#[test]
fn decoder_scratch_and_frame_pool_prepare_sixty_four_channels() {
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::sync_channel(1);
    let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);
    let samples = crate::EngineConfig::MAX_FRAME_SIZE * crate::EngineConfig::MAX_INPUT_CHANNELS;

    assert!(state.resampler_buffer.data.capacity() >= samples * 2);
    assert!(state.resample_output_buffer.capacity() >= samples * 2);
    assert!(state.resample_staging.data.capacity() >= samples * 4);
    assert!(state.chunk_buffer.capacity() >= samples);
    assert!(state.frame_send_buffer.capacity() >= samples);
    assert_eq!(state.frame_buffer_pool.len(), 8);
    assert!(
        state
            .frame_buffer_pool
            .iter()
            .all(|buffer| buffer.capacity() >= samples)
    );

    let mut scratch = [
        &mut state.resampler_buffer.data,
        &mut state.resample_output_buffer,
        &mut state.resample_staging.data,
        &mut state.chunk_buffer,
        &mut state.frame_send_buffer,
    ];
    let mut original_ptrs = Vec::with_capacity(scratch.len());
    for (index, buffer) in scratch.iter_mut().enumerate() {
        let required = match index {
            0 | 1 => samples * 2,
            2 => samples * 4,
            _ => samples,
        };
        original_ptrs.push(buffer.as_ptr());
        DecoderState::ensure_buffer_len(buffer, required).unwrap();
    }
    for (buffer, original_ptr) in scratch.iter().zip(original_ptrs) {
        assert_eq!(buffer.as_ptr(), original_ptr);
    }

    for buffer in &mut state.frame_buffer_pool {
        let original_ptr = buffer.as_ptr();
        DecoderState::ensure_buffer_len(buffer, samples).unwrap();
        assert_eq!(buffer.as_ptr(), original_ptr);
    }
}

#[test]
fn decoder_shutdown_does_not_block_on_a_stuck_worker() {
    let (command_tx, _command_rx) = crossbeam::channel::unbounded();
    let (_response_tx, response_rx) = crossbeam::channel::unbounded();
    let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_secs(1)));
    let (_async_error_tx, async_error_rx) = crossbeam::channel::unbounded();
    let mut decoder = super::DecoderThread {
        command_tx,
        response_inbox: std::sync::Mutex::new(super::DecoderResponseInbox {
            rx: response_rx,
            pending: std::collections::VecDeque::new(),
            buffered: std::collections::HashMap::new(),
            abandoned: std::collections::HashSet::new(),
        }),
        next_request_id: std::sync::atomic::AtomicU64::new(1),
        cancelled_attempt_through: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        thread_handle: Some(handle),
        async_error_rx,
        exit_status: crate::engine::worker_death::WorkerExitStatus::new(),
    };

    let started = std::time::Instant::now();
    decoder.shutdown_with_timeout(Duration::from_millis(20));

    assert!(started.elapsed() < Duration::from_millis(250));
    assert!(decoder.thread_handle.is_none());
}

#[test]
fn decoder_late_reply_cannot_acknowledge_a_newer_request() {
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (_async_error_tx, async_error_rx) = crossbeam::channel::unbounded();
    let mut decoder = super::DecoderThread {
        command_tx,
        response_inbox: std::sync::Mutex::new(super::DecoderResponseInbox {
            rx: response_rx,
            pending: std::collections::VecDeque::new(),
            buffered: std::collections::HashMap::new(),
            abandoned: std::collections::HashSet::new(),
        }),
        next_request_id: std::sync::atomic::AtomicU64::new(1),
        cancelled_attempt_through: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        thread_handle: None,
        async_error_rx,
        exit_status: crate::engine::worker_death::WorkerExitStatus::new(),
    };

    let stale_id = decoder.send_command(DecoderCommand::Pause).unwrap();
    let live_id = decoder.send_command(DecoderCommand::Resume).unwrap();
    assert!(matches!(command_rx.recv().unwrap(), DecoderCommand::Pause));
    assert!(matches!(command_rx.recv().unwrap(), DecoderCommand::Resume));
    decoder.abandon_request(stale_id);
    response_tx
        .send(super::super::DecoderResponse::Error("late".into()))
        .unwrap();
    response_tx.send(super::super::DecoderResponse::Ok).unwrap();

    assert!(matches!(
        decoder.try_recv_response_for(live_id),
        Some(super::super::DecoderResponse::Ok)
    ));
    decoder.thread_handle = None;
}

#[test]
fn send_or_interrupt_returns_unsent_message_with_interrupting_command() {
    let (message_tx, message_rx) = crossbeam::channel::bounded(1);
    message_tx.send(DecoderMessage::EndOfStream).unwrap();

    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    command_tx
        .send(DecoderCommand::QueueNext(PathBuf::from("next.wav").into()))
        .unwrap();

    let result = send_or_interrupt(&message_tx, &command_rx, DecoderMessage::Flush).unwrap();
    let Some((DecoderCommand::QueueNext(_), pending)) = result else {
        panic!("expected QueueNext command with the unsent message");
    };

    assert!(matches!(pending, DecoderMessage::Flush));
    assert!(matches!(
        message_rx.try_recv().unwrap(),
        DecoderMessage::EndOfStream
    ));
}

#[test]
fn send_or_interrupt_errors_when_queue_stays_full() {
    let (message_tx, _message_rx) = crossbeam::channel::bounded(1);
    message_tx.send(DecoderMessage::EndOfStream).unwrap();

    let (_command_tx, command_rx) = crossbeam::channel::unbounded();

    let result = send_or_interrupt(&message_tx, &command_rx, DecoderMessage::Flush);

    assert!(result.unwrap_err().contains("queue stuck"));
}

#[test]
fn silent_source_fallback_send_is_interruptible_when_queue_full() {
    let (message_tx, message_rx) = crossbeam::channel::bounded(1);
    message_tx.send(DecoderMessage::Flush).unwrap();
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (response_tx, _response_rx) = crossbeam::channel::unbounded();
    command_tx.send(DecoderCommand::Stop).unwrap();

    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);
        state.start_silent_source(2);
        #[cfg(all(target_os = "macos", feature = "hal"))]
        {
            state.hal_reader = None;
        }
        let result = state.process_hal_input(&message_tx, &command_rx, &response_tx, 16, 48_000);
        done_tx.send(result).ok();
    });

    let result = done_rx.recv_timeout(std::time::Duration::from_millis(250));
    drop(message_rx);
    let result = result.expect("silent-source send blocked instead of honoring Stop command");
    let (_sent, cmd) = result.expect("silent-source processing failed");
    assert!(matches!(cmd, Some(DecoderCommand::Stop)));
}

#[test]
fn decoder_frame_buffer_handoff_has_no_allocation_fallback() {
    let source = include_str!("../decoder_thread.rs");
    assert!(
        !source.contains(concat!("Err(_) => Vec::", "with_capacity(len)")),
        "decoder frame handoff must use preallocated/recycled buffers instead of allocating on recycle miss"
    );
}

#[test]
fn exact_decoder_block_transfers_ownership_without_sample_copies() {
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);
    let mut decoded = DecodedAudio::new(AudioSpec {
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 32,
        total_frames: None,
    });
    decoded.samples = vec![0.25; 2_048];
    let decoded_allocation = decoded.samples.as_ptr();
    state.decode_buffer = Some(decoded);

    assert!(state.queue_decoded_samples().unwrap());
    assert_eq!(state.resampler_buffer.data.as_ptr(), decoded_allocation);
    let frame_data = state
        .take_exact_decoded_block(2_048)
        .expect("exact decoded block should transfer directly");
    assert_eq!(frame_data.as_ptr(), decoded_allocation);
    assert!(state.resampler_buffer.is_empty());
}

#[test]
fn ensure_buffer_len_errors_instead_of_growing_capacity() {
    let mut buffer = Vec::with_capacity(4);

    DecoderState::ensure_buffer_len(&mut buffer, 4).unwrap();
    assert_eq!(buffer.len(), 4);
    assert_eq!(buffer.capacity(), 4);

    let err = DecoderState::ensure_buffer_len(&mut buffer, 5).unwrap_err();
    assert!(err.contains("too small"));
    assert_eq!(buffer.capacity(), 4);
}

#[test]
fn hal_input_reloads_stale_cipher_before_reading() {
    let source = include_str!("decoder_state.rs");
    let reload_call = source
        .find("!self.reload_hal_cipher_if_needed()")
        .expect("HAL input path should refresh stale encryption ciphers");
    let read_call = source
        .find("let frames_read = reader.read(&mut self.hal_input_buffer)")
        .expect("HAL input path should read from the shared-memory reader");

    assert!(
        source.contains("reader.needs_cipher_reload()")
            && source.contains("reader.reload_cipher()"),
        "decoder should detect and reload stale HAL input ciphers"
    );
    assert!(
        reload_call < read_call,
        "decoder must reload a stale cipher before reading, otherwise key rotation yields silence"
    );
}

#[test]
fn sample_queue_consume_advances_cursor_without_front_memmove() {
    let mut queue = SampleQueue::new();
    queue.extend_from_slice(&[0.0, 1.0, 2.0, 3.0]);

    let original_ptr = queue.as_slice().as_ptr();
    queue.consume(2);

    assert_eq!(queue.as_slice(), &[2.0, 3.0]);
    assert_eq!(queue.as_slice().as_ptr(), unsafe { original_ptr.add(2) });
}

#[test]
fn hal_read_frame_count_converts_to_sample_count() {
    let frame_size = 1024;
    let channels = 2;
    let buffer_len = frame_size * channels;

    assert_eq!(
        frames_to_sample_count(frame_size, channels, buffer_len),
        buffer_len
    );
    assert_eq!(frames_to_sample_count(192, channels, buffer_len), 384);
    assert_eq!(
        frames_to_sample_count(frame_size + 1, channels, buffer_len),
        buffer_len
    );
}

#[test]
fn hal_input_guard_allows_normal_float_pcm() {
    let mut samples = vec![-1.25, -0.5, 0.0, 0.5, 1.25, 2.0];

    let trip = guard_hal_input_block(&mut samples);

    assert_eq!(trip, None);
    assert_eq!(samples, vec![-1.25, -0.5, 0.0, 0.5, 1.25, 2.0]);
}

#[test]
fn hal_input_guard_silences_impossible_peak() {
    let mut samples = vec![0.1, -0.2, 36.4, 0.3];

    let trip = guard_hal_input_block(&mut samples).expect("guard should trip");

    assert_eq!(trip.invalid_samples, 0);
    assert_eq!(trip.over_limit_samples, 1);
    assert_eq!(trip.peak, 36.4);
    assert!(samples.iter().all(|&sample| sample == 0.0));
}

#[test]
fn hal_input_guard_silences_non_finite_samples() {
    let mut samples = vec![0.1, f32::NAN, f32::INFINITY, -0.2];

    let trip = guard_hal_input_block(&mut samples).expect("guard should trip");

    assert_eq!(trip.invalid_samples, 2);
    assert_eq!(trip.over_limit_samples, 0);
    assert_eq!(trip.peak, 0.2);
    assert!(samples.iter().all(|&sample| sample == 0.0));
}

#[test]
fn silent_source_fallback_uses_configured_channel_count() {
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);
    state.start_silent_source(6);
    #[cfg(all(target_os = "macos", feature = "hal"))]
    {
        state.hal_reader = None;
    }

    let (message_tx, message_rx) = crossbeam::channel::bounded(1);
    let (_command_tx, command_rx) = crossbeam::channel::unbounded();
    let (response_tx, _response_rx) = crossbeam::channel::unbounded();

    let (processed, pending) = state
        .process_hal_input(&message_tx, &command_rx, &response_tx, 128, 48_000)
        .unwrap();

    assert!(processed);
    assert!(pending.is_none());
    let DecoderMessage::Frame(frame) = message_rx.try_recv().unwrap() else {
        panic!("expected silent audio frame");
    };
    assert_eq!(frame.num_frames, 128);
    assert_eq!(frame.num_channels, 6);
    assert_eq!(frame.data.len(), 128 * 6);
    assert!(frame.data.iter().all(|&sample| sample == 0.0));
}

/// Regression test for the decoder thread blocking on `recv()` when inactive.
///
/// When the thread is paused and the command sender is dropped, it must exit
/// promptly instead of waiting forever for the next command.
#[test]
fn paused_decoder_thread_exits_on_disconnected_sender() {
    let (message_tx, _message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();

    // Keep the recycle sender alive so the decoder thread does not exit for
    // an unrelated reason.
    let _recycle_guard = recycle_tx;

    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, _async_error_rx) = crossbeam::channel::unbounded();

    let handle = std::thread::Builder::new()
        .name("decoder-disconnect-test".into())
        .spawn(move || {
            run_decoder_thread(
                message_tx,
                command_rx,
                response_tx,
                event_tx,
                48_000,
                1024,
                recycle_rx,
                DsdOutputMode::Disabled,
                async_error_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        })
        .expect("spawn decoder thread");

    // Pause the thread so its next command wait is on the inactive path.
    command_tx.send(DecoderCommand::Pause).unwrap();
    let pause_response = response_rx
        .recv_timeout(BARRIER_DEADLINE)
        .expect("pause command should be acknowledged");
    assert!(matches!(pause_response, super::super::DecoderResponse::Ok));

    // Drop the only command sender.  The inactive decoder thread must notice
    // the disconnect and exit instead of blocking on recv() indefinitely.
    drop(command_tx);

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        done_tx.send(()).ok();
    });

    done_rx
        .recv_timeout(SHUTDOWN_DEADLINE)
        .expect("paused decoder thread should exit after command sender is dropped");
}

#[test]
fn play_sends_flush_before_ack() {
    let (temp, _mono) = sotf_testkit::audio::temp_sine_wav(0.5, 48_000, 2, 440.0).unwrap();
    let (message_tx, message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let _recycle_guard = recycle_tx;
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, _async_error_rx) = crossbeam::channel::unbounded();

    let handle = std::thread::Builder::new()
        .name("decoder-flush-order-test".into())
        .spawn(move || {
            run_decoder_thread(
                message_tx,
                command_rx,
                response_tx,
                event_tx,
                48_000,
                1024,
                recycle_rx,
                DsdOutputMode::Disabled,
                async_error_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        })
        .expect("spawn decoder thread");

    command_tx
        .send(DecoderCommand::Play(
            crate::AudioSource::File(temp.path().to_path_buf()),
            1,
        ))
        .unwrap();
    // Order pin: the FIRST message is Flush; the ack follows it.
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));

    // Settle: stop the now-active decoder, draining async frames until the
    // barrier Flush (FIFO ⇒ everything before it predates the Stop). Drain
    // BEFORE reading the ack: the Stop arm enqueues its Flush before the
    // ack (the documented invariant), so awaiting the ack first wedges
    // against a message queue full of live frames.
    command_tx.send(DecoderCommand::Stop).unwrap();
    loop {
        match message_rx.recv_timeout(BARRIER_DEADLINE).unwrap() {
            DecoderMessage::Flush => break,
            DecoderMessage::Frame(_) => {}
            other @ DecoderMessage::EndOfStream => {
                panic!("unexpected message before barrier Flush: {other:?}")
            }
        }
    }
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));

    command_tx.send(DecoderCommand::Shutdown).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        done_tx.send(()).ok();
    });
    done_rx
        .recv_timeout(SHUTDOWN_DEADLINE)
        .expect("decoder thread should exit after Shutdown");
}

#[test]
#[serial_test::serial]
fn playat_seek_failure_reverts_to_silence() {
    use crate::decoder::service_resolver::{
        ResolvedServiceStream, clear_service_stream_resolver, set_service_stream_resolver,
    };
    use std::io::Cursor;
    use std::sync::Arc;

    // Process-global resolver: the guard restores None even on panic.
    // #[serial] (not folding: this thread-harness test lives cross-module
    // from the folding test, where run_decoder_thread is invisible)
    // excludes the other resolver test in decoder/core.rs.
    struct ResolverGuard;
    impl Drop for ResolverGuard {
        fn drop(&mut self) {
            clear_service_stream_resolver();
        }
    }
    let _resolver_guard = ResolverGuard;

    // Service PCM seeks always fail (production behavior): load succeeds,
    // seek fails deterministically with no files, network, or timing.
    let pcm_samples: Vec<f32> = vec![0.5, -0.5, 0.25, -0.25];
    let pcm_bytes: Vec<u8> = pcm_samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    set_service_stream_resolver(Arc::new(move |service, track_id| {
        assert_eq!(service, crate::ServiceId::Spotify);
        assert_eq!(track_id, "b5-track");
        Ok(ResolvedServiceStream::Pcm {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            total_frames: Some(2),
            reader: Box::new(Cursor::new(pcm_bytes.clone())),
        })
    }));

    let (message_tx, message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let _recycle_guard = recycle_tx;
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, _async_error_rx) = crossbeam::channel::unbounded();

    let handle = std::thread::Builder::new()
        .name("decoder-b5-revert-test".into())
        .spawn(move || {
            run_decoder_thread(
                message_tx,
                command_rx,
                response_tx,
                event_tx,
                48_000,
                1024,
                recycle_rx,
                DsdOutputMode::Disabled,
                async_error_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        })
        .expect("spawn decoder thread");

    let source = crate::AudioSource::ServiceStream {
        service: crate::ServiceId::Spotify,
        track_id: "b5-track".to_string(),
    };
    command_tx
        .send(DecoderCommand::PlayAt(source, 1.0, 1))
        .unwrap();

    // Explicit failure, ordered: Flush precedes the Error ack (same arm),
    // and the DecoderError event carries the seek cause.
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Error(message) if message == "Failed to seek during play_at"
    ));
    assert!(matches!(
        event_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        ThreadEvent::DecoderTagged { attempt: 1, event }
            if matches!(*event, ThreadEvent::DecoderError(ref message) if message.contains("Seeking not supported"))
    ));

    // Silence proof, FIFO-causal (no timing): nothing may appear between
    // this arm's Flush and the barrier Stop's Flush.
    assert!(message_rx.try_recv().is_err());
    command_tx.send(DecoderCommand::Stop).unwrap();
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(message_rx.try_recv().is_err());

    // Recovery: the thread is not wedged; a real file plays afterwards.
    let (temp, _mono) = sotf_testkit::audio::temp_sine_wav(0.5, 48_000, 2, 440.0).unwrap();
    command_tx
        .send(DecoderCommand::Play(
            crate::AudioSource::File(temp.path().to_path_buf()),
            2,
        ))
        .unwrap();
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Frame(_)
    ));

    command_tx.send(DecoderCommand::Shutdown).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        done_tx.send(()).ok();
    });
    done_rx
        .recv_timeout(SHUTDOWN_DEADLINE)
        .expect("decoder thread should exit after Shutdown");
}

/// Regression test for the upmixer silence bug with cross-rate resampling.
///
/// Root cause: the rubato resampler produces a variable number of output frames
/// per input chunk (e.g. ~940 frames for 48 kHz → 44.1 kHz with a 1024-frame
/// input block).  If those sub-`frame_size` blocks were forwarded directly to
/// the processing thread, plugins whose hop size equals `frame_size` (like the
/// upmixer at hop = 1024) would never accumulate enough input to fire an FFT
/// block, producing complete silence.
///
/// The fix is a `resample_staging` buffer that accumulates resampled output and
/// only emits complete `frame_size`-frame blocks.  This test verifies the
/// staging logic in isolation: when fed chunks smaller than `frame_size` the
/// staging buffer must hold them, and when the accumulated total reaches
/// `frame_size` it must emit exactly one full block.
#[test]
fn test_resample_staging_emits_full_frame_size_blocks() {
    let frame_size: usize = 1024;
    let channels: usize = 2;
    let send_chunk_len = frame_size * channels;

    // Simulate the resampler producing ~940 frames per 1024-frame input
    // (48 kHz → 44.1 kHz ratio ≈ 0.91875).
    let resampled_chunk_frames: usize = 940;
    let resampled_chunk_len = resampled_chunk_frames * channels;

    let mut staging = SampleQueue::new();
    let mut emitted_blocks: usize = 0;

    // Feed several resampled chunks and count how many full blocks are emitted.
    // Two chunks of 940 = 1880 samples → one complete 1024-frame block with
    // 856 frames left in staging.
    for chunk_idx in 0..4 {
        // Each sample is tagged with chunk index for easy debugging.
        let chunk: Vec<f32> = (0..resampled_chunk_len)
            .map(|i| (chunk_idx * 1000 + i) as f32)
            .collect();
        staging.extend_from_slice(&chunk);

        while staging.len() >= send_chunk_len {
            staging.consume(send_chunk_len);
            emitted_blocks += 1;
        }
    }

    // 4 chunks × 1880 samples = 7520 samples.
    // 7520 / 2048 = 3 full blocks (6144 samples), remainder 1376 samples = 688 frames.
    assert_eq!(
        emitted_blocks, 3,
        "Expected 3 full blocks after 4 × 940-frame chunks"
    );
    let expected_remainder = (4 * resampled_chunk_len) - (3 * send_chunk_len);
    assert_eq!(
        staging.len(),
        expected_remainder,
        "Staging buffer should hold the partial remainder (688 frames)"
    );
    assert!(
        staging.len() < send_chunk_len,
        "Remainder must be less than one full block"
    );

    // Feed one more chunk: 1376 + 1880 = 3256 → 1 more full block.
    let chunk: Vec<f32> = vec![0.0; resampled_chunk_len];
    staging.extend_from_slice(&chunk);
    while staging.len() >= send_chunk_len {
        staging.consume(send_chunk_len);
        emitted_blocks += 1;
    }
    assert_eq!(
        emitted_blocks, 4,
        "Expected a fourth full block after the fifth chunk"
    );
}

#[test]
fn mixed_stream_commands_emit_exactly_one_flush_each() {
    let (temp, _mono) = sotf_testkit::audio::temp_sine_wav(0.5, 48_000, 2, 440.0).unwrap();
    let (message_tx, message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let _recycle_guard = recycle_tx;
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, _async_error_rx) = crossbeam::channel::unbounded();

    let handle = std::thread::Builder::new()
        .name("decoder-flush-count-test".into())
        .spawn(move || {
            run_decoder_thread(
                message_tx,
                command_rx,
                response_tx,
                event_tx,
                48_000,
                1024,
                recycle_rx,
                DsdOutputMode::Disabled,
                async_error_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        })
        .expect("spawn decoder thread");

    // Drain concurrently so no arm ever blocks; the count is exact
    // because Shutdown ends the stream (disconnect totality).
    let flush_count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let drainer_count = std::sync::Arc::clone(&flush_count);
    let drainer = std::thread::spawn(move || {
        loop {
            match message_rx.recv() {
                Ok(DecoderMessage::Flush) => {
                    drainer_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let file = || crate::AudioSource::File(temp.path().to_path_buf());
    let expect_ok = |what: &str| {
        assert!(
            matches!(
                response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
                DecoderResponse::Ok
            ),
            "{what} must ack Ok"
        );
    };

    command_tx.send(DecoderCommand::Play(file(), 1)).unwrap();
    expect_ok("Play");
    command_tx.send(DecoderCommand::Pause).unwrap();
    expect_ok("Pause");
    command_tx.send(DecoderCommand::QueueNext(file())).unwrap();
    expect_ok("QueueNext");
    command_tx.send(DecoderCommand::CancelNext).unwrap();
    expect_ok("CancelNext");
    command_tx.send(DecoderCommand::Seek(0.1)).unwrap();
    // Either outcome Flushes first (the arm sends before attempting),
    // so the count holds whichever path executes: Ok when the Pause
    // won the race against EOF, "No decoder" when EOF auto-stopped.
    match response_rx.recv_timeout(BARRIER_DEADLINE).unwrap() {
        DecoderResponse::Ok => {}
        DecoderResponse::Error(e) if e == "No decoder" => {}
        other @ DecoderResponse::Error(_) => {
            panic!("Seek must ack Ok or No-decoder, got {other:?}")
        }
    }
    command_tx.send(DecoderCommand::Stop).unwrap();
    expect_ok("Stop");
    // No acknowledgment by design; FIFO order still applies.
    command_tx
        .send(DecoderCommand::StartSilentSource(2))
        .unwrap();
    command_tx.send(DecoderCommand::Play(file(), 2)).unwrap();
    expect_ok("Play");
    command_tx.send(DecoderCommand::Stop).unwrap();
    expect_ok("Stop");

    command_tx.send(DecoderCommand::Shutdown).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        done_tx.send(()).ok();
    });
    done_rx
        .recv_timeout(SHUTDOWN_DEADLINE)
        .expect("decoder thread should exit after Shutdown");
    drainer.join().unwrap();

    // Five stream commands, five Flushes; Pause, QueueNext,
    // CancelNext, and StartSilentSource contribute zero.
    assert_eq!(flush_count.load(std::sync::atomic::Ordering::SeqCst), 5);
}

#[test]
fn async_decode_error_reports_adopted_tag_and_replay_recovers() {
    // A5: backpressure the decoder's output queue totally (never
    // drain it): the frame send trips queue-stuck, the loop reports
    // ONE tagged async error — the ADOPTED tag, proving the arm
    // adopted the carried identity — and stops the phase. Draining
    // + re-Play then recovers on the live thread under a new tag:
    // error-stop is not death. Barriers, not sleeps: channel
    // receipts order every step (the stuck trip itself takes
    // production time; the deadline fails loud, it never sleeps).
    let (temp, _mono) = sotf_testkit::audio::temp_sine_wav(2.0, 48_000, 2, 440.0).unwrap();
    let (message_tx, message_rx) = crossbeam::channel::bounded(4);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let _recycle_guard = recycle_tx;
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, async_error_rx) = crossbeam::channel::unbounded();

    let handle = std::thread::Builder::new()
        .name("decoder-async-error-test".into())
        .spawn(move || {
            run_decoder_thread(
                message_tx,
                command_rx,
                response_tx,
                event_tx,
                48_000,
                1024,
                recycle_rx,
                DsdOutputMode::Disabled,
                async_error_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            )
        })
        .expect("spawn decoder thread");

    let file = || crate::AudioSource::File(temp.path().to_path_buf());
    command_tx.send(DecoderCommand::Play(file(), 7)).unwrap();
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    // Barrier 1: the tagged async error (queue-stuck under total
    // backpressure — nobody drains message_rx).
    let error = async_error_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("queue-stuck must report exactly once");
    assert_eq!(error.attempt, 7);
    assert!(
        error.message.contains("queue stuck"),
        "unexpected error text: {}",
        error.message
    );
    // Exactly one report: the phase stopped with its error.
    assert!(async_error_rx.try_recv().is_err());
    // Recovery on the live thread: drain, re-Play under a new tag,
    // frames flow again — then Stop (acked barrier: no frame send
    // can follow it, so the no-error assert below is deterministic,
    // not a race with a second stuck trip).
    while message_rx.try_recv().is_ok() {}
    command_tx.send(DecoderCommand::Play(file(), 8)).unwrap();
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Frame(_)
    ));
    command_tx.send(DecoderCommand::Stop).unwrap();
    // Drain to the Stop arm's Flush before reading its ack: the arm
    // enqueues Flush first (the documented invariant), so awaiting the
    // ack first wedges against a message queue full of live frames.
    loop {
        match message_rx.recv_timeout(BARRIER_DEADLINE).unwrap() {
            DecoderMessage::Flush => break,
            DecoderMessage::Frame(_) => {}
            other @ DecoderMessage::EndOfStream => {
                panic!("unexpected message before barrier Flush: {other:?}")
            }
        }
    }
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    assert!(async_error_rx.try_recv().is_err());

    command_tx.send(DecoderCommand::Shutdown).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        done_tx.send(()).ok();
    });
    done_rx
        .recv_timeout(SHUTDOWN_DEADLINE)
        .expect("decoder thread should exit after Shutdown");
}

#[test]
fn buffered_explicit_capture_is_drained_without_synthetic_frame_pacing() {
    use driver_common::{CaptureInput, CaptureSource, DriverConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    // A ready transport owns its clock. With an immediate downstream consumer,
    // draining this finite burst must not add 5 ms (HAL) or 10 ms (non-HAL) per
    // block. The two-second margin is deliberately far above the data-copy cost
    // and below those 5.1/10.2-second artificial delays, not an audio deadline.
    const BLOCKS: usize = 1024;
    const FRAMES: usize = 512;
    #[derive(Debug)]
    struct BufferedCapture(AtomicUsize);
    impl CaptureInput for BufferedCapture {
        fn configuration(&self) -> DriverConfig {
            DriverConfig::new(48_000, FRAMES as u32, 2)
        }
        fn available_frames(&self) -> usize {
            BLOCKS.saturating_sub(self.0.load(Ordering::Acquire)) * FRAMES
        }
        fn read_frames(&self, output: &mut [f32], expected: DriverConfig) -> usize {
            if expected != self.configuration()
                || output.len() < FRAMES * 2
                || self.available_frames() == 0
            {
                return 0;
            }
            let block = self.0.fetch_add(1, Ordering::AcqRel);
            output[..FRAMES * 2].fill((block + 1) as f32 / 2048.0);
            FRAMES
        }
    }
    let (message_tx, message_rx) = crossbeam::channel::bounded(8);
    let (event_tx, _event_rx) = crossbeam::channel::bounded(64);
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let mut decoder = super::DecoderThread::new(
        message_tx,
        event_tx,
        48_000,
        FRAMES,
        recycle_rx,
        DsdOutputMode::Disabled,
    )
    .unwrap();
    decoder
        .send_command(DecoderCommand::StartCaptureSource(
            CaptureSource::new(BufferedCapture(AtomicUsize::new(0))),
            2,
        ))
        .unwrap();
    decoder.send_command(DecoderCommand::Resume).unwrap();
    let mut started = None;
    for index in 0..BLOCKS {
        let frame = loop {
            if let DecoderMessage::Frame(frame) = message_rx.recv_timeout(BARRIER_DEADLINE).unwrap()
            {
                break frame;
            }
        };
        if started.is_none() {
            started = Some(Instant::now());
        }
        assert_eq!(frame.num_frames, FRAMES);
        assert_eq!(frame.num_channels, 2);
        assert!(
            frame
                .data
                .iter()
                .all(|&sample| sample == (index + 1) as f32 / 2048.0)
        );
        recycle_tx.send(frame.data).unwrap();
    }
    let elapsed = started.unwrap().elapsed();
    decoder.shutdown();
    assert!(
        elapsed < Duration::from_secs(2),
        "ready capture was artificially paced: {elapsed:?}"
    );
}

#[test]
#[serial_test::serial]
fn idle_service_pcm_responds_to_pause_stop_and_shutdown() {
    use crate::decoder::service_resolver::{
        ResolvedServiceStream, clear_service_stream_resolver, set_service_stream_resolver,
    };
    use std::io::{ErrorKind, Read};
    use std::sync::Arc;
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            clear_service_stream_resolver();
        }
    }
    struct IdleReader(std::sync::mpsc::Sender<()>);
    impl Read for IdleReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.send(());
            std::thread::sleep(Duration::from_millis(20));
            Err(ErrorKind::WouldBlock.into())
        }
    }
    let _guard = Guard;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    set_service_stream_resolver(Arc::new(move |_, _| {
        Ok(ResolvedServiceStream::Pcm {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            total_frames: None,
            reader: Box::new(IdleReader(entered_tx.clone())),
        })
    }));
    let (message_tx, message_rx) = crossbeam::channel::bounded(8);
    let (event_tx, event_rx) = crossbeam::channel::bounded(32);
    let (response_tx, response_rx) = crossbeam::channel::unbounded();
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (async_error_tx, async_error_rx) = crossbeam::channel::unbounded();
    let handle = std::thread::spawn(move || {
        run_decoder_thread(
            message_tx,
            command_rx,
            response_tx,
            event_tx,
            48_000,
            1024,
            recycle_rx,
            DsdOutputMode::Disabled,
            async_error_tx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
        )
    });
    let source = || crate::AudioSource::ServiceStream {
        service: crate::ServiceId::Spotify,
        track_id: "idle".into(),
    };
    command_tx.send(DecoderCommand::Play(source(), 1)).unwrap();
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    entered_rx.recv_timeout(BARRIER_DEADLINE).unwrap();
    command_tx.send(DecoderCommand::Pause).unwrap();
    assert!(matches!(
        response_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        DecoderResponse::Ok
    ));
    while entered_rx.try_recv().is_ok() {}
    command_tx.send(DecoderCommand::Resume).unwrap();
    assert!(matches!(
        response_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        DecoderResponse::Ok
    ));
    entered_rx.recv_timeout(BARRIER_DEADLINE).unwrap();
    command_tx.send(DecoderCommand::Stop).unwrap();
    assert!(matches!(
        message_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        DecoderResponse::Ok
    ));
    while entered_rx.try_recv().is_ok() {}
    command_tx.send(DecoderCommand::Play(source(), 2)).unwrap();
    assert!(matches!(
        message_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderMessage::Flush
    ));
    assert!(matches!(
        response_rx.recv_timeout(BARRIER_DEADLINE).unwrap(),
        DecoderResponse::Ok
    ));
    entered_rx.recv_timeout(BARRIER_DEADLINE).unwrap();
    command_tx.send(DecoderCommand::Shutdown).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        done_tx.send(handle.join()).unwrap();
    });
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(async_error_rx.try_recv().is_err());
    assert!(!event_rx.try_iter().any(|event| matches!(event, ThreadEvent::DecoderTagged { event, .. } if matches!(*event, ThreadEvent::DecoderError(_) | ThreadEvent::DecoderEndOfStream))));
}

#[test]
fn decoder_command_queue_is_bounded_and_recovers_after_drain() {
    let (decoder, rx) = super::DecoderThread::command_probe();
    let mut accepted = 0usize;
    let mut full_error = None;
    for _ in 0..(super::DECODER_COMMAND_CAPACITY + 8) {
        match decoder.send_command(DecoderCommand::Pause) {
            Ok(_) => accepted += 1,
            Err(e) => {
                full_error = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        accepted,
        super::DECODER_COMMAND_CAPACITY,
        "decoder command queue must cap outstanding commands"
    );
    let err = full_error.expect("overflow must surface an error to the caller");
    assert!(
        err.contains("full"),
        "overflow error must name the full queue: {err}"
    );
    assert!(
        matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(DecoderCommand::Pause)
        ),
        "queued command must remain deliverable after overflow"
    );
    decoder
        .send_command(DecoderCommand::Pause)
        .expect("queue must accept again after draining one slot");
}

#[test]
fn decoder_shutdown_is_delivered_when_command_queue_is_full() {
    let (mut decoder, rx) = super::DecoderThread::command_probe();
    for _ in 0..super::DECODER_COMMAND_CAPACITY {
        decoder.send_command(DecoderCommand::Pause).unwrap();
    }
    let drainer = std::thread::spawn(move || {
        let mut seen = Vec::new();
        while let Ok(cmd) = rx.recv_timeout(Duration::from_secs(5)) {
            let is_shutdown = matches!(cmd, DecoderCommand::Shutdown);
            seen.push(cmd);
            if is_shutdown {
                break;
            }
        }
        seen
    });
    decoder.shutdown();
    let seen = drainer.join().expect("drainer thread must finish");
    assert_eq!(seen.len(), super::DECODER_COMMAND_CAPACITY + 1);
    assert!(
        matches!(seen.last(), Some(DecoderCommand::Shutdown)),
        "shutdown must be delivered after the queued commands, got {seen:?}"
    );
}

#[test]
fn send_decoder_message_survives_transient_backpressure_longer_than_200ms() {
    let (message_tx, message_rx) = crossbeam::channel::bounded(1);
    message_tx.send(DecoderMessage::Flush).unwrap();

    let (_command_tx, command_rx) = crossbeam::channel::unbounded();
    let (response_tx, _response_rx) = crossbeam::channel::unbounded();
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);

    // Drain after 350 ms (> 200 ms old timeout) to simulate a USB DAC clock switch.
    let drainer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(350));
        let _ = message_rx.recv().unwrap();
        message_rx.recv_timeout(Duration::from_secs(2)).unwrap()
    });

    let res = state.send_decoder_message(
        &message_tx,
        &command_rx,
        &response_tx,
        DecoderMessage::EndOfStream,
    );
    assert!(
        matches!(res, Ok(None)),
        "transient backpressure >200ms must not fail the decoder: {res:?}"
    );
    let delivered = drainer.join().unwrap();
    assert!(matches!(delivered, DecoderMessage::EndOfStream));
}

#[test]
fn send_decoder_message_wakes_immediately_on_stop_during_backpressure() {
    let (message_tx, _message_rx) = crossbeam::channel::bounded(1);
    message_tx.send(DecoderMessage::Flush).unwrap();

    let (command_tx, command_rx) = crossbeam::channel::unbounded();
    let (response_tx, _response_rx) = crossbeam::channel::unbounded();
    let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
    let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);

    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        command_tx.send(DecoderCommand::Stop).unwrap();
    });

    let start = std::time::Instant::now();
    let res = state.send_decoder_message(
        &message_tx,
        &command_rx,
        &response_tx,
        DecoderMessage::Frame(crate::AudioFrame::silent(16, 2, 44_100)),
    );
    sender.join().unwrap();
    assert!(
        matches!(res, Ok(Some(DecoderCommand::Stop))),
        "Stop must interrupt backpressured send immediately: {res:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "Stop wakeup should be prompt, took {:?}",
        start.elapsed()
    );
}

#[test]
fn decoder_resamples_44100_to_96000_and_192000_without_capacity_error() {
    let tmp = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let input_frames = 44_100usize / 4; // 0.25 s at 44.1 kHz
    {
        let mut writer = hound::WavWriter::create(tmp.path(), spec).unwrap();
        for i in 0..input_frames {
            let t = i as f32 / 44_100.0;
            let sample = ((2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 16_000.0) as i16;
            writer.write_sample(sample).unwrap();
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
    }

    for target_rate in [96_000u32, 192_000u32] {
        let (message_tx, message_rx) = crossbeam::channel::unbounded();
        let (_command_tx, command_rx) = crossbeam::channel::unbounded();
        let (response_tx, _response_rx) = crossbeam::channel::unbounded();
        let (event_tx, _event_rx) = super::super::event_channel(64);
        let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
        let mut state = DecoderState::new(recycle_rx, DsdOutputMode::Disabled);

        state
            .play(
                crate::AudioSource::File(tmp.path().to_path_buf()),
                target_rate,
                1024,
            )
            .expect("decoder play with upsampling must succeed");

        loop {
            match state
                .decode_chunk(
                    &message_tx,
                    &command_rx,
                    &response_tx,
                    &event_tx,
                    1024,
                    target_rate,
                )
                .expect("resampling decode_chunk must not error")
            {
                super::types::DecoderLoopAction::Continue => {}
                super::types::DecoderLoopAction::Stop => break,
                super::types::DecoderLoopAction::Interrupted(cmd) => {
                    panic!("unexpected interrupt: {cmd:?}");
                }
            }
        }

        let mut total_out_frames = 0usize;
        let mut saw_eos = false;
        while let Ok(msg) = message_rx.try_recv() {
            match msg {
                DecoderMessage::Frame(frame) => {
                    assert_eq!(frame.sample_rate, target_rate);
                    assert_eq!(frame.num_channels, 2);
                    assert!(
                        frame.data.iter().all(|s| s.is_finite()),
                        "resampled samples must all be finite for target_rate={target_rate}"
                    );
                    total_out_frames += frame.num_frames;
                }
                DecoderMessage::EndOfStream => saw_eos = true,
                DecoderMessage::Flush => {}
            }
        }

        let expected = (input_frames as f64 * f64::from(target_rate) / 44_100.0) as usize;
        assert!(
            saw_eos,
            "must emit EndOfStream for target_rate={target_rate}"
        );
        assert!(
            total_out_frames > expected * 8 / 10 && total_out_frames < expected * 13 / 10,
            "unexpected resampled frame count for {target_rate}Hz: got {total_out_frames}, expected ~{expected}"
        );
    }
}

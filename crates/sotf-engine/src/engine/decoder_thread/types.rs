use super::super::{
    DecoderAsyncError, DecoderCommand, DecoderMessage, DecoderResponse, ThreadEvent,
};
use super::decoder_state::DecoderState;
use crate::DsdOutputMode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(all(target_os = "macos", feature = "hal")), allow(dead_code))]
pub(super) struct HalInputGuardTrip {
    pub(super) peak: f32,
    pub(super) invalid_samples: usize,
    pub(super) over_limit_samples: usize,
}

/// Action returned by decode loop
pub(super) enum DecoderLoopAction {
    Continue,
    Stop,
    Interrupted(DecoderCommand),
}

/// Handle a single `DecoderCommand` identically across top-of-loop, HAL interrupt,
/// and decode-chunk interrupt paths. Returns `true` if `Shutdown` was requested.
#[allow(
    clippy::too_many_arguments,
    reason = "shared decoder command dispatcher across all loop entry points"
)]
#[expect(
    clippy::same_functions_in_if_condition,
    reason = "cancellation watermark is deliberately re-read after load and seek; it can advance during either"
)]
fn handle_decoder_command(
    cmd: DecoderCommand,
    state: &mut DecoderState,
    message_tx: &crossbeam::channel::Sender<DecoderMessage>,
    response_tx: &Sender<DecoderResponse>,
    event_tx: &super::super::EventSender,
    target_sample_rate: u32,
    frame_size: usize,
    cancelled_attempt_through: &AtomicU64,
) -> bool {
    match cmd {
        DecoderCommand::Play(source, attempt) => {
            // Flush-before-ack: emit Flush even if cancelled so the manager's
            // flushes_sent / prepared_pause_flushes counters stay in lockstep.
            message_tx.send(DecoderMessage::Flush).ok();
            if attempt <= cancelled_attempt_through.load(Ordering::Acquire) {
                response_tx
                    .send(DecoderResponse::Error("Play request cancelled".into()))
                    .ok();
                return false;
            }
            // Adopt-first: the tag identifies this phase even when the open below NACKs.
            state.current_attempt = attempt;
            state.stop();
            #[cfg(feature = "streaming")]
            state.clear_stream_metadata(event_tx);
            if let Err(e) = state.play(source, target_sample_rate, frame_size) {
                log::warn!("[Decoder Thread] Play failed: {e}");
                event_tx
                    .try_send(
                        ThreadEvent::DecoderError(e).with_decode_attempt(state.current_attempt),
                    )
                    .ok();
                response_tx
                    .send(DecoderResponse::Error(
                        "Failed to start playback".to_string(),
                    ))
                    .ok();
            } else if attempt <= cancelled_attempt_through.load(Ordering::Acquire) {
                state.stop();
                response_tx
                    .send(DecoderResponse::Error("Play request cancelled".into()))
                    .ok();
            } else {
                response_tx.send(DecoderResponse::Ok).ok();
            }
        }
        DecoderCommand::PlayAt(source, position, attempt) => {
            // Flush-before-ack: emit Flush even if cancelled so the manager's
            // flushes_sent / prepared_pause_flushes counters stay in lockstep.
            message_tx.send(DecoderMessage::Flush).ok();
            if attempt <= cancelled_attempt_through.load(Ordering::Acquire) {
                response_tx
                    .send(DecoderResponse::Error("Play request cancelled".into()))
                    .ok();
                return false;
            }
            // Adopt-first: see the Play arm.
            state.current_attempt = attempt;
            state.stop();
            #[cfg(feature = "streaming")]
            state.clear_stream_metadata(event_tx);
            if let Err(e) = state.play(source, target_sample_rate, frame_size) {
                log::warn!("[Decoder Thread] PlayAt (load) failed: {e}");
                event_tx
                    .try_send(
                        ThreadEvent::DecoderError(e).with_decode_attempt(state.current_attempt),
                    )
                    .ok();
                response_tx
                    .send(DecoderResponse::Error(
                        "Failed to start playback".to_string(),
                    ))
                    .ok();
            } else if attempt <= cancelled_attempt_through.load(Ordering::Acquire) {
                state.stop();
                response_tx
                    .send(DecoderResponse::Error("Play request cancelled".into()))
                    .ok();
            } else if let Err(e) = state.seek(position) {
                log::warn!("[Decoder Thread] PlayAt (seek) failed: {e}");
                // Revert the wrong-position load so it never emits from the wrong position.
                state.stop();
                event_tx
                    .try_send(
                        ThreadEvent::DecoderError(e).with_decode_attempt(state.current_attempt),
                    )
                    .ok();
                response_tx
                    .send(DecoderResponse::Error(
                        "Failed to seek during play_at".to_string(),
                    ))
                    .ok();
            } else if attempt <= cancelled_attempt_through.load(Ordering::Acquire) {
                state.stop();
                response_tx
                    .send(DecoderResponse::Error("Play request cancelled".into()))
                    .ok();
            } else {
                event_tx
                    .try_send(
                        ThreadEvent::SeekComplete.with_decode_attempt(state.current_attempt),
                    )
                    .ok();
                response_tx.send(DecoderResponse::Ok).ok();
            }
        }
        DecoderCommand::StartSilentSource(channels) => {
            state.start_silent_source(channels);
        }
        DecoderCommand::StartCaptureSource(source, channels) => {
            state.start_capture_source(source, channels);
        }
        DecoderCommand::Pause => {
            state.paused = true;
            log::debug!("[Decoder Thread] Paused");
            response_tx.send(DecoderResponse::Ok).ok();
        }
        DecoderCommand::Resume => {
            state.paused = false;
            log::debug!("[Decoder Thread] Resumed");
            response_tx.send(DecoderResponse::Ok).ok();
        }
        DecoderCommand::Seek(position) => {
            message_tx.send(DecoderMessage::Flush).ok();
            if let Err(e) = state.seek(position) {
                log::warn!("[Decoder Thread] Seek failed: {e}");
                response_tx.send(DecoderResponse::Error(e)).ok();
            } else {
                event_tx
                    .try_send(
                        ThreadEvent::SeekComplete.with_decode_attempt(state.current_attempt),
                    )
                    .ok();
                response_tx.send(DecoderResponse::Ok).ok();
            }
        }
        DecoderCommand::QueueNext(source) => {
            log::debug!("[Decoder Thread] Queued next: {}", source.display_name());
            state.queued_next = Some(source);
            response_tx.send(DecoderResponse::Ok).ok();
        }
        DecoderCommand::CancelNext => {
            log::debug!("[Decoder Thread] Cancelled queued next");
            state.queued_next = None;
            response_tx.send(DecoderResponse::Ok).ok();
        }
        DecoderCommand::Stop => {
            state.stop();
            #[cfg(feature = "streaming")]
            state.clear_stream_metadata(event_tx);
            message_tx.send(DecoderMessage::Flush).ok();
            log::debug!("[Decoder Thread] Stopped");
            response_tx.send(DecoderResponse::Ok).ok();
        }
        DecoderCommand::Shutdown => {
            log::debug!("[Decoder Thread] Shutting down");
            return true;
        }
    }
    false
}

/// Main decoder thread function
#[allow(
    clippy::too_many_arguments,
    reason = "thread entry point: one argument per decoder runtime resource"
)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "thread entry point keeps a Result so spawn plumbing can surface startup failures"
)]
pub(super) fn run_decoder_thread(
    message_tx: crossbeam::channel::Sender<DecoderMessage>,
    command_rx: crossbeam::channel::Receiver<DecoderCommand>,
    response_tx: Sender<DecoderResponse>,
    event_tx: impl Into<super::super::EventSender>,
    target_sample_rate: u32,
    frame_size: usize,
    recycle_rx: Receiver<Vec<f32>>,
    dsd_output: DsdOutputMode,
    async_error_tx: Sender<DecoderAsyncError>,
    cancelled_attempt_through: Arc<AtomicU64>,
) -> Result<(), String> {
    let event_tx = event_tx.into();
    // Enable FTZ/DAZ CPU flags, mirroring the processing thread: the
    // resampler FIR below can ring denormals out on decaying tails, and
    // flushing them keeps the elevated-priority decoder thread cheap.
    sotf_plugins::enable_ftz_daz();
    // The HAL reader feeds every downstream audio stage. Leaving it at the
    // default QoS lets unrelated filesystem/UI work starve it even though the
    // CoreAudio callback itself is realtime, which presents as ring underruns.
    // Use the same soft realtime/QoS class as DSP processing; hard
    // THREAD_TIME_CONSTRAINT_POLICY remains reserved for backend callbacks.
    #[cfg(target_os = "macos")]
    {
        match super::super::rt_priority::set_realtime_priority(
            super::super::rt_priority::RtPriority::Processing,
            None,
        ) {
            Ok(true) => log::info!("[Decoder Thread] Audio-work priority set successfully"),
            Ok(false) => {
                log::debug!("[Decoder Thread] Audio-work priority unavailable on platform");
            }
            Err(error) => {
                log::warn!("[Decoder Thread] Failed to set audio-work priority: {error}");
            }
        }
    }

    let mut state = DecoderState::new(recycle_rx, dsd_output);
    let mut consecutive_empty_driver_polls: u32 = 0;

    log::info!(
        "[Decoder Thread] Started - target {target_sample_rate}Hz, frame size {frame_size}"
    );

    loop {
        // Check for commands (non-blocking when playing/silent, blocking when stopped/paused)
        let is_active = (state.decoder.is_some() && !state.paused) || state.driver_source.active;
        let command = if is_active {
            command_rx.try_recv().ok()
        } else if state.decoder.is_none() {
            // Completely idle (no open decoder, no driver source): block with
            // zero wakeups until a command arrives or the sender disconnects.
            match command_rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        } else {
            // Paused with an open stream: wake coarsely to poll metadata or
            // detect cancelled attempts without 1 kHz spinning.
            match command_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(cmd) => Some(cmd),
                Err(crossbeam::channel::RecvTimeoutError::Timeout) => None,
                Err(crossbeam::channel::RecvTimeoutError::Disconnected) => break,
            }
        };

        if let Some(cmd) = command
            && handle_decoder_command(
                cmd,
                &mut state,
                &message_tx,
                &response_tx,
                &event_tx,
                target_sample_rate,
                frame_size,
                &cancelled_attempt_through,
            )
        {
            break;
        }

        // The manager can time out between the final open check and this
        // iteration's first frame. Do not publish a late-started stream.
        if state.current_attempt != 0
            && state.decoder.is_some()
            && state.current_attempt <= cancelled_attempt_through.load(Ordering::Acquire)
        {
            state.stop();
        }

        #[cfg(feature = "streaming")]
        state.poll_stream_metadata(&event_tx);

        // Generate frames based on mode
        if state.driver_source.active && !state.paused {
            // HAL Input / Silent Source mode
            match state.process_hal_input(
                &message_tx,
                &command_rx,
                &response_tx,
                frame_size,
                target_sample_rate,
            ) {
                Ok((true, _)) => {
                    consecutive_empty_driver_polls = 0;
                    // Frame processed successfully — rely on backpressure from message_tx.
                }
                Ok((false, pending_cmd)) => {
                    if let Some(cmd) = pending_cmd {
                        consecutive_empty_driver_polls = 0;
                        if handle_decoder_command(
                            cmd,
                            &mut state,
                            &message_tx,
                            &response_tx,
                            &event_tx,
                            target_sample_rate,
                            frame_size,
                            &cancelled_attempt_through,
                        ) {
                            return Ok(());
                        }
                    } else {
                        consecutive_empty_driver_polls =
                            consecutive_empty_driver_polls.saturating_add(1);
                        // Adaptive backoff when no capture frames are arriving:
                        // stay responsive (~2 ms) between audio blocks, then
                        // back off to 10 ms during extended silence to cut idle
                        // CPU wakeups on the elevated decoder thread by 10x.
                        let sleep_ms = if consecutive_empty_driver_polls > 20 {
                            10
                        } else {
                            2
                        };
                        std::thread::sleep(Duration::from_millis(sleep_ms));
                    }
                }
                Err(e) => {
                    crate::rate_limited_log!(warn, 5, "[Decoder Thread] HAL input error: {}", e);
                    state.stop();
                    #[cfg(feature = "streaming")]
                    state.clear_stream_metadata(&event_tx);
                    async_error_tx
                        .send(DecoderAsyncError {
                            attempt: state.current_attempt,
                            message: e,
                        })
                        .ok();
                }
            }

            // Explicit capture transports already supply a clock through
            // availability and downstream backpressure. Do not pace their
            // successful reads a second time (or treat them as disconnected HAL).
            if !state.driver_source.has_explicit_source() {
                #[cfg(all(target_os = "macos", feature = "hal"))]
                {
                    if state.hal_reader.as_ref().is_none_or(|r| !r.is_connected()) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                #[cfg(not(all(target_os = "macos", feature = "hal")))]
                {
                    let frame_duration_ms =
                        (frame_size as f64 / f64::from(target_sample_rate) * 1000.0) as u64;
                    std::thread::sleep(Duration::from_millis(frame_duration_ms));
                }
            }
        } else if state.decoder.is_some() && !state.paused {
            // File playback mode: decode from file
            match state.decode_chunk(
                &message_tx,
                &command_rx,
                &response_tx,
                &event_tx,
                frame_size,
                target_sample_rate,
            ) {
                Ok(DecoderLoopAction::Continue) => {}
                Ok(DecoderLoopAction::Stop) => {
                    state.stop();
                    #[cfg(feature = "streaming")]
                    state.clear_stream_metadata(&event_tx);
                }
                Ok(DecoderLoopAction::Interrupted(cmd)) => {
                    if handle_decoder_command(
                        cmd,
                        &mut state,
                        &message_tx,
                        &response_tx,
                        &event_tx,
                        target_sample_rate,
                        frame_size,
                        &cancelled_attempt_through,
                    ) {
                        break;
                    }
                }
                Err(e) => {
                    crate::rate_limited_log!(warn, 5, "[Decoder Thread] Error: {}", e);
                    state.stop();
                    #[cfg(feature = "streaming")]
                    state.clear_stream_metadata(&event_tx);
                    async_error_tx
                        .send(DecoderAsyncError {
                            attempt: state.current_attempt,
                            message: e,
                        })
                        .ok();
                }
            }
        }
    }

    Ok(())
}

//! `RemoteIO` feeder protocol, independently testable without an `AudioUnit`.

use super::super::{PlaybackCommand, PlaybackStopAck, ProcessingMessage, ThreadEvent};
use super::misc::{SPIN_MS_RINGBUFFER, write_chunk_bulk};
use super::playback_state::PlaybackState;
use crate::engine::kernel::{EngineClock, EngineTime};
use crate::engine::playback_kernel::{
    FlushMode, PlaybackAction, PlaybackInput, PlaybackKernel, RingObservation,
};
use rtrb::Producer;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;

#[inline]
fn observe_stub_ring(state: &PlaybackState, producer: &Producer<f32>) -> RingObservation {
    RingObservation {
        free_slots: producer.slots(),
        buffer_capacity: state.capacity,
        callback_flush_completed: flush_completed(state, producer),
        callback_active: state.callback_active.load(Ordering::Acquire),
        callback_count: 0,
        total_callback_samples: 0,
        stream_error_count: 0,
        underrun_count: 0,
        output_generation: state.output_generation,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keeps native worker dependencies explicit for portable protocol tests"
)]
pub(super) fn run_feeder(
    message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
    command_rx: crossbeam::channel::Receiver<PlaybackCommand>,
    event_tx: super::super::EventSender,
    sample_rate: u32,
    channels: usize,
    mut producer: Producer<f32>,
    state: Arc<PlaybackState>,
    recycle_tx: SyncSender<Vec<f32>>,
) -> Result<(), String> {
    if sample_rate == 0 || channels == 0 || state.capacity < channels {
        return Err("iOS feeder requires a valid format and space for one audio frame".into());
    }
    let mut pending_output_event = Some(ThreadEvent::PlaybackOutputChanged {
        incident: None,
        generation: state.output_generation,
        channels,
        device: None,
        access: crate::OutputAccessStatus::Shared,
    });
    let clock = EngineClock::new();
    let mut kernel = PlaybackKernel::ios_stub(clock.now());
    let mut pending_stop_ack: Option<super::super::ReplySender<PlaybackStopAck>> = None;
    // Keep ownership and a sample cursor across bounded ring writes. The cursor
    // advances only by whole interleaved frames, preserving channel alignment.
    let mut pending_frame: Option<(crate::AudioFrame, usize)> = None;
    let mut running = true;

    let execute_stub_actions = |actions: crate::engine::kernel::StackEffects<PlaybackAction, 8>,
                                kernel: &mut PlaybackKernel,
                                pending_stop_ack: &mut Option<
        super::super::ReplySender<PlaybackStopAck>,
    >,
                                pending_frame: &mut Option<(crate::AudioFrame, usize)>,
                                running: &mut bool| {
        for action in actions {
            match action {
                PlaybackAction::StoreVolumeBits(bits) => {
                    state.volume.store(bits, Ordering::Relaxed);
                }
                PlaybackAction::StoreMuted(muted) => {
                    state.muted.store(muted, Ordering::Relaxed);
                }
                PlaybackAction::SetCallbackPaused(paused) => {
                    state.paused.store(paused, Ordering::Release);
                }
                PlaybackAction::SetStopLatched(latched) => {
                    state.stop_latched.store(latched, Ordering::Release);
                }
                PlaybackAction::RequestCallbackFlush => {
                    state.flush_requested.store(true, Ordering::Release);
                }
                PlaybackAction::ResetUnderrunCounter => {}
                PlaybackAction::RecyclePendingFrame => {
                    if let Some((frame, _)) = pending_frame.take() {
                        recycle_tx.try_send(frame.data).ok();
                    }
                }
                PlaybackAction::SwapAndFoldOutputMeter { epoch: _, send_event: _ } => {
                    swap_fold_stub_residual(&state, &mut kernel.epoch_peak_max);
                }
                PlaybackAction::EmitStatsSnapshot { .. } => {}
                PlaybackAction::FinalizePendingStopAck { .. } => {
                    finalize_pending_stop_ack(
                        pending_stop_ack,
                        &state,
                        &mut kernel.epoch_peak_max,
                        kernel.meter_epoch,
                    );
                }
                PlaybackAction::AdoptEpoch { epoch, finalized } => {
                    if epoch != kernel.meter_epoch {
                        if !finalized {
                            state.reset_output_meter();
                        }
                        kernel.commit_epoch_adoption(epoch);
                    }
                }
                PlaybackAction::EmitDrained => {
                    log::info!("[Playback Thread iOS] Ring buffer drained");
                    event_tx.try_send(kernel.drained_event()).ok();
                }
                PlaybackAction::HandleDrainTimeout(_) => {
                    log::warn!("[Playback Thread iOS] Drain timeout, signaling completion");
                    event_tx.try_send(kernel.drained_event()).ok();
                }
                PlaybackAction::EmitUnderrun(_)
                | PlaybackAction::ResolveIncident { .. }
                | PlaybackAction::ProbeCoreAudioDeviceIdentity
                | PlaybackAction::TriggerStreamRecovery { .. } => {}
                PlaybackAction::WaitForDrain { millis } => {
                    std::thread::sleep(std::time::Duration::from_millis(millis));
                }
                PlaybackAction::ExitLoop => {
                    *running = false;
                }
            }
        }
    };

    // Main loop: read from processing queue and write to ring buffer
    while running {
        if let Some(event) = pending_output_event.take() {
            pending_output_event = event_tx
                .try_send(event)
                .err()
                .map(crossbeam::channel::TrySendError::into_inner);
        }
        // Check for commands
        if let Ok(command) = command_rx.try_recv() {
            let obs = observe_stub_ring(&state, &producer);
            let now = clock.now();
            match command {
                PlaybackCommand::SetVolume(vol) => {
                    let eff = kernel.step(PlaybackInput::SetVolume(vol), obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
                PlaybackCommand::Mute(muted) => {
                    let eff = kernel.step(PlaybackInput::Mute(muted), obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
                PlaybackCommand::Pause => {
                    let eff = kernel.step(PlaybackInput::Pause, obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
                PlaybackCommand::PrepareStreamFlush => {
                    let eff = kernel.step(PlaybackInput::PrepareStreamFlush, obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
                PlaybackCommand::Resume { epoch } => {
                    let eff = kernel.step(PlaybackInput::Resume { epoch }, obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
                PlaybackCommand::UpdateSampleRate(new_rate) => {
                    if new_rate != sample_rate {
                        log::warn!(
                            "[Playback Thread iOS] Sample rate change {sample_rate}→{new_rate} not supported at runtime on iOS"
                        );
                    }
                }
                PlaybackCommand::UpdateChannels(new_ch) => {
                    if new_ch != channels {
                        log::warn!(
                            "[Playback Thread iOS] Channel count change {channels}→{new_ch} not supported at runtime on iOS"
                        );
                    }
                }
                PlaybackCommand::Reconfigure(request) => {
                    if !request.ticket.try_begin_execution() {
                        request
                            .reply_tx
                            .send(Err(
                                "iOS playback reconfiguration was cancelled before execution"
                                    .to_string(),
                            ))
                            .ok();
                    } else if !request.ticket.try_complete_execution() {
                        request
                            .reply_tx
                            .send(Err(
                                "iOS playback reconfiguration was cancelled before completion"
                                    .to_string(),
                            ))
                            .ok();
                    } else if request.requested.sample_rate == sample_rate
                        && request.requested.channels == channels
                    {
                        request
                            .reply_tx
                            .send(Ok(super::super::PlaybackConfiguration {
                                output_generation: state.output_generation,
                                sample_rate,
                                channels,
                            }))
                            .ok();
                    } else {
                        request
                            .reply_tx
                            .send(Err(format!(
                                "iOS RemoteIO runtime reconfiguration from {}Hz/{}ch to {}Hz/{}ch is unsupported; rebuild the engine",
                                sample_rate,
                                channels,
                                request.requested.sample_rate,
                                request.requested.channels,
                            )))
                            .ok();
                    }
                }
                PlaybackCommand::Stop(request) => {
                    let eff = kernel.step(PlaybackInput::StopRequested, obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                    pending_stop_ack = Some(request.reply_tx);
                }
                PlaybackCommand::Shutdown => {
                    log::debug!("[Playback Thread iOS] Shutting down");
                    let eff = kernel.step(PlaybackInput::ShutdownRequested, obs, now);
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                }
            }
            if !running {
                break;
            }
        }

        let obs = observe_stub_ring(&state, &producer);
        if kernel.flush_mode == FlushMode::WaitingForDrain && obs.callback_flush_completed {
            kernel.callback_flushed();
        }
        // Stop completion never stalls the loop: once quiesce (ring
        // empty plus callback inactive) is observed after the arm, the
        // terminal record answers exactly once.
        let eff = kernel.step(PlaybackInput::PollQuiesceAndIncident, obs, clock.now());
        execute_stub_actions(
            eff,
            &mut kernel,
            &mut pending_stop_ack,
            &mut pending_frame,
            &mut running,
        );

        if kernel.flush_mode == FlushMode::DroppingUntilResume {
            std::thread::sleep(std::time::Duration::from_millis(SPIN_MS_RINGBUFFER));
            continue;
        }

        // Read from message queue
        let (message, mut sample_offset) = if let Some((frame, offset)) = pending_frame.take() {
            (Ok(ProcessingMessage::Frame(frame)), offset)
        } else {
            (message_rx.try_recv(), 0)
        };
        match message {
            Ok(ProcessingMessage::Frame(frame)) => {
                if kernel.drops_frames() || kernel.paused {
                    recycle_tx.try_send(frame.data).ok();
                    continue;
                }

                if frame.sample_rate != sample_rate
                    || frame.num_channels != channels
                    || frame.num_frames.checked_mul(channels) != Some(frame.data.len())
                {
                    event_tx
                        .try_send(ThreadEvent::ProcessingError(format!(
                            "iOS playback requires valid {sample_rate}Hz/{channels}ch frames, received {}Hz/{}ch with {} samples for {} frames",
                            frame.sample_rate, frame.num_channels, frame.data.len(), frame.num_frames
                        )))
                        .ok();
                    recycle_tx.try_send(frame.data).ok();
                    continue;
                }

                // A FIFO Flush starts an asynchronous callback drain. Retain
                // following fresh audio until that drain can no longer erase it.
                if !obs.callback_flush_completed {
                    pending_frame = Some((frame, sample_offset));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }

                // Publish at most the available whole frames per iteration so
                // even a block larger than the ring makes progress. Reenter the
                // command loop before retrying a retained suffix.
                let remaining = frame.data.len() - sample_offset;
                if remaining == 0 {
                    recycle_tx.try_send(frame.data).ok();
                    continue;
                }
                let write_samples = (producer.slots() / channels * channels).min(remaining);
                if write_samples == 0 {
                    pending_frame = Some((frame, sample_offset));
                    std::thread::sleep(std::time::Duration::from_millis(SPIN_MS_RINGBUFFER));
                    continue;
                }
                if let Ok(chunk) = producer.write_chunk_uninit(write_samples) {
                    write_chunk_bulk(
                        chunk,
                        &frame.data[sample_offset..sample_offset + write_samples],
                    );
                    sample_offset += write_samples;
                } else {
                    pending_frame = Some((frame, sample_offset));
                    std::thread::sleep(std::time::Duration::from_millis(SPIN_MS_RINGBUFFER));
                    continue;
                }
                if sample_offset < frame.data.len() {
                    pending_frame = Some((frame, sample_offset));
                    continue;
                }
                recycle_tx.try_send(frame.data).ok();
            }
            Ok(ProcessingMessage::EndOfStream) => {
                let eff = kernel.step(PlaybackInput::MessageEndOfStream, obs, clock.now());
                execute_stub_actions(
                    eff,
                    &mut kernel,
                    &mut pending_stop_ack,
                    &mut pending_frame,
                    &mut running,
                );
            }
            Ok(ProcessingMessage::Flush) => {
                let eff = kernel.step(PlaybackInput::MessageFlush, obs, clock.now());
                execute_stub_actions(
                    eff,
                    &mut kernel,
                    &mut pending_stop_ack,
                    &mut pending_frame,
                    &mut running,
                );
            }
            Err(crossbeam::channel::TryRecvError::Empty) => {
                if kernel.end_of_stream {
                    let eff = kernel.step(PlaybackInput::CheckEmptyQueueDrain, obs, clock.now());
                    execute_stub_actions(
                        eff,
                        &mut kernel,
                        &mut pending_stop_ack,
                        &mut pending_frame,
                        &mut running,
                    );
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            Err(crossbeam::channel::TryRecvError::Disconnected) => {
                let eff = kernel.step(
                    PlaybackInput::CheckDisconnectedQueueDrain,
                    obs,
                    clock.now(),
                );
                execute_stub_actions(
                    eff,
                    &mut kernel,
                    &mut pending_stop_ack,
                    &mut pending_frame,
                    &mut running,
                );
                if !running {
                    log::debug!("[Playback Thread iOS] Queue disconnected");
                    break;
                }
            }
        }
    }

    log::debug!("[Playback Thread iOS] Stopped");
    Ok(())
}

/// Answer a pending Stop with its terminal record, if any.
fn finalize_pending_stop_ack(
    pending: &mut Option<super::super::ReplySender<PlaybackStopAck>>,
    meter: &PlaybackState,
    epoch_peak_max: &mut f32,
    meter_epoch: u64,
) -> bool {
    let Some(reply_tx) = pending.take() else {
        return false;
    };
    swap_fold_stub_residual(meter, epoch_peak_max);
    reply_tx
        .send(PlaybackStopAck {
            epoch: meter_epoch,
            epoch_peak_max: *epoch_peak_max,
        })
        .ok();
    true
}

/// Adopt a playback epoch from a Resume command, fencing the old stream.
#[cfg(test)]
fn adopt_stub_epoch(
    meter: &PlaybackState,
    meter_epoch: &mut u64,
    epoch_peak_max: &mut f32,
    end_of_stream: &mut bool,
    drain_start: &mut Option<std::time::Instant>,
    epoch: u64,
    finalized: bool,
) {
    let mut kernel = PlaybackKernel::ios_stub(EngineTime::ZERO);
    kernel.meter_epoch = *meter_epoch;
    kernel.epoch_peak_max = *epoch_peak_max;
    kernel.end_of_stream = *end_of_stream;
    if epoch != kernel.meter_epoch && !finalized {
        meter.reset_output_meter();
    }
    kernel.commit_epoch_adoption(epoch);
    *meter_epoch = kernel.meter_epoch;
    *epoch_peak_max = kernel.epoch_peak_max;
    *end_of_stream = kernel.end_of_stream;
    if !*end_of_stream {
        *drain_start = None;
    }
}

/// Swap the callback residual into the epoch cumulative peak.
fn swap_fold_stub_residual(meter: &PlaybackState, epoch_peak_max: &mut f32) {
    let window_peak = f32::from_bits(
        meter
            .output_peak_bits
            .swap(0.0f32.to_bits(), Ordering::Relaxed),
    );
    meter.clipped_sample_count.swap(0, Ordering::Relaxed);
    if window_peak.is_finite() && window_peak > *epoch_peak_max {
        *epoch_peak_max = window_peak;
    }
}

/// Swap the residual and build the drained receipt (sole builder).
#[cfg(test)]
fn snapshot_drained_receipt(
    meter: &PlaybackState,
    epoch_peak_max: &mut f32,
    meter_epoch: u64,
    flushes_processed: u64,
) -> ThreadEvent {
    swap_fold_stub_residual(meter, epoch_peak_max);
    let mut kernel = PlaybackKernel::ios_stub(EngineTime::ZERO);
    kernel.meter_epoch = meter_epoch;
    kernel.epoch_peak_max = *epoch_peak_max;
    kernel.flushes_processed = flushes_processed;
    kernel.drained_event()
}

fn flush_completed(state: &PlaybackState, producer: &Producer<f32>) -> bool {
    if !state.flush_requested.load(Ordering::Acquire) {
        return true;
    }
    if producer.slots() == state.capacity && !state.callback_active.load(Ordering::Acquire) {
        // Empty ring and no old callback in flight: clearing an empty flush
        // is safe even if hardware has stopped requesting buffers.
        state.flush_requested.store(false, Ordering::Release);
        true
    } else {
        false
    }
}

#[cfg(test)]
#[path = "feeder_tests.rs"]
mod tests;

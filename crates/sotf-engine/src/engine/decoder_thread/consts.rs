use super::super::DecoderCommand;
use std::time::Duration;

pub(super) const SEND_OR_INTERRUPT_MAX_RETRIES: usize = 200;

/// Maximum time the decoder will wait on a full downstream queue before
/// declaring the pipeline stalled. Hardware sample-rate switches (e.g. a USB
/// DAC re-clocking from 44.1 kHz to 96 kHz) and plugin host rebuilds routinely
/// pause output consumption for 0.3-1.5 s, so a 200 ms timeout is far too short
/// and causes false fatal crashes. Incoming `DecoderCommand`s (Stop, Pause,
/// Seek, Shutdown) still interrupt immediately via `crossbeam::channel::Select`.
pub(super) const DECODER_OUTPUT_STALL_TIMEOUT_MS: u64 = 3_000;

/// Float PCM in `CoreAudio` can exceed 1.0 briefly, but values this large are
/// unsafe and indicate a feedback loop, stale/corrupt shared memory, or a
/// format/key mismatch. Drop the whole block instead of feeding a runaway path.
#[cfg_attr(not(all(target_os = "macos", feature = "hal")), allow(dead_code))]
pub(super) const HAL_INPUT_RUNAWAY_PEAK_LIMIT: f32 = 8.0;

/// Maximum engine block size (frames) used to pre-size decoder/processing
/// scratch buffers. Blocks larger than this still work, but may allocate once
/// on the first oversized call.
pub(super) const MAX_ENGINE_BLOCK_FRAMES: usize = 8192;

/// Maximum source width used to pre-size engine decoder scratch buffers.
pub(super) const MAX_ENGINE_CHANNELS: usize = crate::EngineConfig::MAX_INPUT_CHANNELS;

/// Worst-case interleaved sample count for one engine block.
pub(super) const MAX_ENGINE_SAMPLE_CAPACITY: usize = MAX_ENGINE_BLOCK_FRAMES * MAX_ENGINE_CHANNELS;

/// Resampler output headroom for the worst common ratio (up to ~2x).
pub(super) const MAX_RESAMPLE_OUTPUT_SAMPLES: usize = MAX_ENGINE_SAMPLE_CAPACITY * 2;

/// Maximum size of resample staging buffer to prevent unbounded growth.
/// Sized for several complete max-size blocks to absorb resampler jitter
/// (e.g., 48kHz→44.1kHz produces slightly smaller blocks per input chunk).
pub(super) const MAX_RESAMPLE_STAGING_SAMPLES: usize = MAX_ENGINE_SAMPLE_CAPACITY * 4;

pub(super) const DECODER_LOCAL_FRAME_POOL_SIZE: usize = 8;

pub(super) const DECODER_LOCAL_FRAME_CAPACITY: usize = MAX_ENGINE_SAMPLE_CAPACITY;

pub(super) enum SendOrInterruptError<T> {
    Timeout(T),
    Disconnected(String),
}

/// Helper to send a message with backpressure handling and interruption support.
/// Uses `crossbeam::channel::Select` to wake immediately on queue space or an
/// arriving command without polling sleeps.
pub(super) fn send_or_interrupt_timeout<T>(
    tx: &crossbeam::channel::Sender<T>,
    rx: &crossbeam::channel::Receiver<DecoderCommand>,
    msg: T,
    timeout: Duration,
) -> Result<Option<(DecoderCommand, T)>, SendOrInterruptError<T>> {
    let msg = match tx.try_send(msg) {
        Ok(()) => return Ok(None),
        Err(crossbeam::channel::TrySendError::Full(returned_msg)) => returned_msg,
        Err(crossbeam::channel::TrySendError::Disconnected(_)) => {
            return Err(SendOrInterruptError::Disconnected(
                "Channel disconnected".to_string(),
            ));
        }
    };
    if let Ok(cmd) = rx.try_recv() {
        return Ok(Some((cmd, msg)));
    }

    let mut msg = Some(msg);
    let mut sel = crossbeam::channel::Select::new();
    let send_idx = sel.send(tx);
    let recv_idx = sel.recv(rx);
    match sel.select_timeout(timeout) {
        Ok(oper) => match oper.index() {
            i if i == send_idx => {
                oper.send(tx, msg.take().unwrap()).map_err(|_| {
                    SendOrInterruptError::Disconnected("Channel disconnected".to_string())
                })?;
                Ok(None)
            }
            i if i == recv_idx => match oper.recv(rx) {
                Ok(cmd) => Ok(Some((cmd, msg.take().unwrap()))),
                Err(_) => Err(SendOrInterruptError::Disconnected(
                    "Command channel disconnected".to_string(),
                )),
            },
            _ => unreachable!(),
        },
        Err(_) => Err(SendOrInterruptError::Timeout(msg.take().unwrap())),
    }
}

/// Helper to send a message with a single 200 ms backpressure slice and
/// immediate command interruption.
#[cfg(test)]
pub(super) fn send_or_interrupt<T>(
    tx: &crossbeam::channel::Sender<T>,
    rx: &crossbeam::channel::Receiver<DecoderCommand>,
    msg: T,
) -> Result<Option<(DecoderCommand, T)>, String> {
    send_or_interrupt_timeout(
        tx,
        rx,
        msg,
        Duration::from_millis(SEND_OR_INTERRUPT_MAX_RETRIES as u64),
    )
    .map_err(|err| match err {
        SendOrInterruptError::Timeout(_) => "Decoder output queue stuck for >200ms".to_string(),
        SendOrInterruptError::Disconnected(reason) => reason,
    })
}

use super::super::DecoderCommand;
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

pub(super) const SPIN_MS_SLEEP_DECODER: u64 = 1;

pub(super) const SEND_OR_INTERRUPT_MAX_RETRIES: usize = 200;

#[cfg(all(target_os = "macos", feature = "hal"))]
pub(super) const HAL_RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

/// Float PCM in CoreAudio can exceed 1.0 briefly, but values this large are
/// unsafe and indicate a feedback loop, stale/corrupt shared memory, or a
/// format/key mismatch. Drop the whole block instead of feeding a runaway path.
#[cfg_attr(not(all(target_os = "macos", feature = "hal")), allow(dead_code))]
pub(super) const HAL_INPUT_RUNAWAY_PEAK_LIMIT: f32 = 8.0;

/// Default engine block size (frames) used to pre-size decoder/processing
/// scratch buffers (covers typical 256–2048 frame blocks; larger blocks grow
/// on demand once without retaining 60–140 MiB for stereo playback).
pub(super) const MAX_ENGINE_BLOCK_FRAMES: usize = 2048;

/// Default source width used to pre-size engine decoder scratch buffers (up to 7.1).
/// Wider streams (up to `EngineConfig::MAX_INPUT_CHANNELS`) grow buffers on demand.
pub(super) const MAX_ENGINE_CHANNELS: usize = 8;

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

/// Helper to send a message with backpressure handling and interruption support.
/// Uses `crossbeam::channel::Select` to wake immediately on queue space or an
/// arriving command without polling sleeps.
pub(super) fn send_or_interrupt<T>(
    tx: &crossbeam::channel::Sender<T>,
    rx: &crossbeam::channel::Receiver<DecoderCommand>,
    msg: T,
) -> Result<Option<(DecoderCommand, T)>, String> {
    let msg = match tx.try_send(msg) {
        Ok(()) => return Ok(None),
        Err(crossbeam::channel::TrySendError::Full(returned_msg)) => returned_msg,
        Err(crossbeam::channel::TrySendError::Disconnected(_)) => {
            return Err("Channel disconnected".to_string());
        }
    };
    if let Ok(cmd) = rx.try_recv() {
        return Ok(Some((cmd, msg)));
    }

    let mut msg = Some(msg);
    let mut sel = crossbeam::channel::Select::new();
    let send_idx = sel.send(tx);
    let recv_idx = sel.recv(rx);
    match sel.select_timeout(Duration::from_millis(SEND_OR_INTERRUPT_MAX_RETRIES as u64)) {
        Ok(oper) => match oper.index() {
            i if i == send_idx => {
                oper.send(tx, msg.take().unwrap())
                    .map_err(|_| "Channel disconnected".to_string())?;
                Ok(None)
            }
            i if i == recv_idx => match oper.recv(rx) {
                Ok(cmd) => Ok(Some((cmd, msg.take().unwrap()))),
                Err(_) => Err("Command channel disconnected".to_string()),
            },
            _ => unreachable!(),
        },
        Err(_) => Err("Decoder output queue stuck for >200ms".to_string()),
    }
}

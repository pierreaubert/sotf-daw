use super::super::output_dither::{DitheredFromF32, TpdfDither};
use super::super::volume_ramp::ensure_callback_ftz;
use super::apply::apply_volume_clamp;
use super::cpal_playback_state::CpalPlaybackState;
use super::cpal_playback_state::read_ring_buffer;
use cpal::traits::DeviceTrait;
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use rtrb::Consumer;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

// This builder serves the public standalone `CpalSink`, including logical to
// hardware channel mapping. The playback-thread builder intentionally owns
// engine-specific recovery telemetry and metering. Keep shared callback
// invariants (ring accounting, gain ramp, clamp, dither) aligned between them.

/// Copy error code recorded by the cpal stream-error callback.
///
/// The callback runs on the driver thread, so it must not format, log, or
/// send events. It maps the cpal error to this code and records it in the
/// sink state; the sink owner thread formats and surfaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum StreamErrorCode {
    DeviceBusy,
    DeviceChanged,
    DeviceNotAvailable,
    HostUnavailable,
    InvalidInput,
    PermissionDenied,
    RealtimeDenied,
    ResourceExhausted,
    StreamInvalidated,
    UnsupportedConfig,
    UnsupportedOperation,
    Xrun,
    BackendError,
    Other,
    /// A cpal error kind added after this code was written.
    UnknownFuture,
}

impl StreamErrorCode {
    /// Map a cpal stream error to its code. Every current `ErrorKind`
    /// variant has an explicit arm; the last arm exists only because
    /// `ErrorKind` is `#[non_exhaustive]`.
    pub(super) fn from_cpal_error(err: &cpal::Error) -> Self {
        match err.kind() {
            cpal::ErrorKind::DeviceBusy => Self::DeviceBusy,
            cpal::ErrorKind::DeviceChanged => Self::DeviceChanged,
            cpal::ErrorKind::DeviceNotAvailable => Self::DeviceNotAvailable,
            cpal::ErrorKind::HostUnavailable => Self::HostUnavailable,
            cpal::ErrorKind::InvalidInput => Self::InvalidInput,
            cpal::ErrorKind::PermissionDenied => Self::PermissionDenied,
            cpal::ErrorKind::RealtimeDenied => Self::RealtimeDenied,
            cpal::ErrorKind::ResourceExhausted => Self::ResourceExhausted,
            cpal::ErrorKind::StreamInvalidated => Self::StreamInvalidated,
            cpal::ErrorKind::UnsupportedConfig => Self::UnsupportedConfig,
            cpal::ErrorKind::UnsupportedOperation => Self::UnsupportedOperation,
            cpal::ErrorKind::Xrun => Self::Xrun,
            cpal::ErrorKind::BackendError => Self::BackendError,
            cpal::ErrorKind::Other => Self::Other,
            _unknown_kind => Self::UnknownFuture,
        }
    }

    /// Slot encoding: 0 means no error recorded, else discriminant + 1.
    pub(super) fn slot(self) -> u32 {
        self as u32 + 1
    }

    pub(super) fn from_slot(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::DeviceBusy),
            2 => Some(Self::DeviceChanged),
            3 => Some(Self::DeviceNotAvailable),
            4 => Some(Self::HostUnavailable),
            5 => Some(Self::InvalidInput),
            6 => Some(Self::PermissionDenied),
            7 => Some(Self::RealtimeDenied),
            8 => Some(Self::ResourceExhausted),
            9 => Some(Self::StreamInvalidated),
            10 => Some(Self::UnsupportedConfig),
            11 => Some(Self::UnsupportedOperation),
            12 => Some(Self::Xrun),
            13 => Some(Self::BackendError),
            14 => Some(Self::Other),
            15 => Some(Self::UnknownFuture),
            _ => None,
        }
    }
}

impl Display for StreamErrorCode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::DeviceBusy => "device busy",
            Self::DeviceChanged => "device changed",
            Self::DeviceNotAvailable => "device not available",
            Self::HostUnavailable => "host unavailable",
            Self::InvalidInput => "invalid input",
            Self::PermissionDenied => "permission denied",
            Self::RealtimeDenied => "realtime denied",
            Self::ResourceExhausted => "resource exhausted",
            Self::StreamInvalidated => "stream invalidated",
            Self::UnsupportedConfig => "unsupported config",
            Self::UnsupportedOperation => "unsupported operation",
            Self::Xrun => "buffer underrun or overrun",
            Self::BackendError => "backend error",
            Self::Other => "other error",
            Self::UnknownFuture => "unknown future cpal error kind",
        };
        f.write_str(text)
    }
}

/// One drained stream error: latest code, cumulative total, cumulative drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StreamErrorSnapshot {
    pub(super) code: StreamErrorCode,
    pub(super) total: u64,
    pub(super) dropped: u64,
}

/// Record a stream error for the sink owner thread. Lock-free and
/// allocation-free; safe to call from the cpal error callback.
///
/// Non-fatal conditions (`Xrun`, `RealtimeDenied`) are routed to their own
/// lock-free state rather than `stream_error_count` so they do not emit fatal
/// `ProcessingError` events or overwrite pending fatal error codes.
/// Fatal errors recorded before the previous one drained overwrite it and
/// count as dropped.
pub(super) fn record_stream_error(state: &CpalPlaybackState, code: StreamErrorCode) {
    match code {
        StreamErrorCode::Xrun => {
            state.underrun_count.fetch_add(1, Ordering::Relaxed);
            return;
        }
        StreamErrorCode::RealtimeDenied => {
            state.realtime_denied.store(true, Ordering::Release);
            return;
        }
        _ => {}
    }
    let total = state.stream_error_count.load(Ordering::Relaxed);
    let consumed = state.stream_error_consumed.load(Ordering::Relaxed);
    if total > consumed {
        state.stream_error_dropped.fetch_add(1, Ordering::Relaxed);
    }
    state
        .stream_error_code
        .store(code.slot(), Ordering::Release);
    state.stream_error_count.fetch_add(1, Ordering::Release);
}

/// Drain the latest recorded stream error, if any. Non-RT threads only.
pub(super) fn take_stream_error(state: &CpalPlaybackState) -> Option<StreamErrorSnapshot> {
    let total = state.stream_error_count.load(Ordering::Acquire);
    if total == state.stream_error_consumed.load(Ordering::Relaxed) {
        return None;
    }
    let code = StreamErrorCode::from_slot(state.stream_error_code.load(Ordering::Acquire))?;
    state.stream_error_consumed.store(total, Ordering::Release);
    Some(StreamErrorSnapshot {
        code,
        total,
        dropped: state.stream_error_dropped.load(Ordering::Relaxed),
    })
}

/// Initialize the rate limiter's `OnceLock` clock on the control thread,
/// so a later rate-limited log never initializes it anywhere else.
fn warm_rate_limit_clock() {
    static GATE: AtomicU64 = AtomicU64::new(0);
    let _ = crate::rate_limit::allow(&GATE, 0);
}

pub(super) fn build_output_stream(
    device: &Device,
    config: &StreamConfig,
    logical_channels: usize,
    state: Arc<CpalPlaybackState>,
    event_tx: super::super::EventSender,
    consumer: Consumer<f32>,
    sample_format: SampleFormat,
) -> Result<Stream, String> {
    warm_rate_limit_clock();
    match sample_format {
        SampleFormat::F32 => {
            build_output_stream_f32(device, config, logical_channels, state, event_tx, consumer)
        }
        SampleFormat::I32 => build_output_stream_int::<i32>(
            device,
            config,
            logical_channels,
            state,
            event_tx,
            consumer,
        ),
        SampleFormat::I16 => build_output_stream_int::<i16>(
            device,
            config,
            logical_channels,
            state,
            event_tx,
            consumer,
        ),
        SampleFormat::U32 => build_output_stream_int::<u32>(
            device,
            config,
            logical_channels,
            state,
            event_tx,
            consumer,
        ),
        SampleFormat::U16 => build_output_stream_int::<u16>(
            device,
            config,
            logical_channels,
            state,
            event_tx,
            consumer,
        ),
        _ => Err(format!("Unsupported sample format: {sample_format:?}")),
    }
}

pub(super) fn build_output_stream_f32(
    device: &Device,
    config: &StreamConfig,
    logical_channels: usize,
    state: Arc<CpalPlaybackState>,
    _event_tx: super::super::EventSender,
    mut consumer: Consumer<f32>,
) -> Result<Stream, String> {
    let state_clone = Arc::clone(&state);
    let error_state = Arc::clone(&state);
    let capacity = state.capacity;
    let hardware_channels = config.channels as usize;
    let sample_rate = config.sample_rate;

    if logical_channels == hardware_channels {
        let stream = device
            .build_output_stream(
                *config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    ensure_callback_ftz();
                    state_clone.callback_count.fetch_add(1, Ordering::Relaxed);
                    read_ring_buffer(&mut consumer, data, data.len(), &state_clone, capacity);
                    apply_volume_clamp(data, &state_clone, logical_channels, sample_rate);
                },
                move |err| {
                    record_stream_error(&error_state, StreamErrorCode::from_cpal_error(&err));
                },
                None,
            )
            .map_err(|e| format!("Failed to build output stream: {e}"))?;

        return Ok(stream);
    }

    let mut scratch = vec![0.0f32; scratch_len(logical_channels)];

    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                ensure_callback_ftz();
                state_clone.callback_count.fetch_add(1, Ordering::Relaxed);
                process_mapped_f32_callback(
                    data,
                    &mut scratch,
                    &mut consumer,
                    &state_clone,
                    capacity,
                    logical_channels,
                    hardware_channels,
                    sample_rate,
                );
            },
            move |err| {
                record_stream_error(&error_state, StreamErrorCode::from_cpal_error(&err));
            },
            None,
        )
        .map_err(|e| format!("Failed to build output stream: {e}"))?;

    Ok(stream)
}

pub(super) fn build_output_stream_int<T>(
    device: &Device,
    config: &StreamConfig,
    logical_channels: usize,
    state: Arc<CpalPlaybackState>,
    _event_tx: super::super::EventSender,
    mut consumer: Consumer<f32>,
) -> Result<Stream, String>
where
    T: DitheredFromF32,
{
    let state_clone = Arc::clone(&state);
    let error_state = Arc::clone(&state);
    let capacity = state.capacity;
    let hardware_channels = config.channels as usize;
    let sample_rate = config.sample_rate;
    let mut scratch = vec![0.0f32; scratch_len(logical_channels)];
    let mut dither = TpdfDither::new(0x6370_616c_7369_6e6b);

    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                ensure_callback_ftz();
                state_clone.callback_count.fetch_add(1, Ordering::Relaxed);
                let requested = data.len();
                let mut offset = 0;
                while offset < requested {
                    if logical_channels == hardware_channels {
                        let chunk_len = (requested - offset).min(scratch.len());
                        read_ring_buffer(
                            &mut consumer,
                            &mut scratch[..chunk_len],
                            chunk_len,
                            &state_clone,
                            capacity,
                        );
                        apply_volume_clamp(
                            &mut scratch[..chunk_len],
                            &state_clone,
                            logical_channels,
                            sample_rate,
                        );
                        let dither_enabled = !state_clone.muted.load(Ordering::Relaxed);
                        for (out, &s) in data[offset..offset + chunk_len]
                            .iter_mut()
                            .zip(&scratch[..chunk_len])
                        {
                            *out = T::from_f32_dithered(s, &mut dither, dither_enabled);
                        }
                        offset += chunk_len;
                    } else {
                        let frames = ((requested - offset) / hardware_channels)
                            .min(scratch.len() / logical_channels);
                        if frames == 0 {
                            data[offset..].fill(T::silence());
                            break;
                        }

                        let logical_len = frames * logical_channels;
                        let hardware_len = frames * hardware_channels;
                        read_ring_buffer(
                            &mut consumer,
                            &mut scratch[..logical_len],
                            logical_len,
                            &state_clone,
                            capacity,
                        );
                        apply_volume_clamp(
                            &mut scratch[..logical_len],
                            &state_clone,
                            logical_channels,
                            sample_rate,
                        );
                        let dither_enabled = !state_clone.muted.load(Ordering::Relaxed);
                        write_logical_to_hardware_int(
                            &scratch[..logical_len],
                            &mut data[offset..offset + hardware_len],
                            logical_channels,
                            hardware_channels,
                            &mut dither,
                            dither_enabled,
                        );
                        offset += hardware_len;
                    }
                }
            },
            move |err| {
                record_stream_error(&error_state, StreamErrorCode::from_cpal_error(&err));
            },
            None,
        )
        .map_err(|e| format!("Failed to build output stream: {e}"))?;

    Ok(stream)
}

fn scratch_len(logical_channels: usize) -> usize {
    let channels = logical_channels.max(1);
    16_384usize.div_ceil(channels) * channels
}

#[allow(
    clippy::too_many_arguments,
    reason = "callback helper receives preallocated ring, format, and timing state explicitly"
)]
fn process_mapped_f32_callback(
    data: &mut [f32],
    scratch: &mut [f32],
    consumer: &mut Consumer<f32>,
    state: &CpalPlaybackState,
    capacity: usize,
    logical_channels: usize,
    hardware_channels: usize,
    sample_rate: u32,
) {
    let mut offset = 0;
    while offset < data.len() {
        let frames =
            ((data.len() - offset) / hardware_channels).min(scratch.len() / logical_channels);
        if frames == 0 {
            data[offset..].fill(0.0);
            break;
        }

        let logical_len = frames * logical_channels;
        let hardware_len = frames * hardware_channels;
        read_ring_buffer(
            consumer,
            &mut scratch[..logical_len],
            logical_len,
            state,
            capacity,
        );
        apply_volume_clamp(
            &mut scratch[..logical_len],
            state,
            logical_channels,
            sample_rate,
        );
        write_logical_to_hardware_f32(
            &scratch[..logical_len],
            &mut data[offset..offset + hardware_len],
            logical_channels,
            hardware_channels,
        );
        offset += hardware_len;
    }
}

pub(super) fn write_logical_to_hardware_f32(
    logical: &[f32],
    hardware: &mut [f32],
    logical_channels: usize,
    hardware_channels: usize,
) {
    hardware.fill(0.0);
    let frames = (logical.len() / logical_channels).min(hardware.len() / hardware_channels);
    for frame in 0..frames {
        let logical_base = frame * logical_channels;
        let hardware_base = frame * hardware_channels;
        let copy_channels = logical_channels.min(hardware_channels);
        hardware[hardware_base..hardware_base + copy_channels]
            .copy_from_slice(&logical[logical_base..logical_base + copy_channels]);
    }
}

fn write_logical_to_hardware_int<T>(
    logical: &[f32],
    hardware: &mut [T],
    logical_channels: usize,
    hardware_channels: usize,
    dither: &mut TpdfDither,
    dither_enabled: bool,
) where
    T: DitheredFromF32,
{
    hardware.fill(T::silence());
    let frames = (logical.len() / logical_channels).min(hardware.len() / hardware_channels);
    for frame in 0..frames {
        let logical_base = frame * logical_channels;
        let hardware_base = frame * hardware_channels;
        let copy_channels = logical_channels.min(hardware_channels);
        for channel in 0..copy_channels {
            let sample = logical[logical_base + channel];
            hardware[hardware_base + channel] =
                T::from_f32_dithered(sample, dither, dither_enabled);
        }
    }
}

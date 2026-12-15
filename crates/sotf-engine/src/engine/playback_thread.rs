use super::worker_death::{WorkerExit, WorkerExitStatus, record_worker_exit};
#[cfg(test)]
use super::{
    AudioEngineState, HostUpdateTicket, PlaybackConfiguration, PlaybackReconfigureRequest,
    PlaybackStopAck,
};
use super::{PendingStopAcks, PlaybackCommand, ProcessingMessage, ThreadEvent};
use crate::{OutputAccessMode, SinkType};
#[cfg(test)]
use arc_swap::ArcSwap;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::SyncSender;

mod apply;
mod build;
mod core_audio_exclusive_mode_guard;
mod coreaudio_mod;
mod frame_writer;
mod misc;
mod pick;
mod playback;
mod playback_state;
mod runtime;
#[cfg(test)]
mod tests;
mod types;

#[cfg(feature = "playback-runtime-harness")]
pub(in crate::engine) use apply::apply_volume_clamp;
#[allow(unused_imports)]
#[cfg(any(test, feature = "playback-runtime-harness"))]
pub(in crate::engine) use frame_writer::{
    FrameWriteOutcome, required_conversion_capacity, write_frame_to_ring,
};
use misc::send_playback_event;
#[cfg(feature = "playback-runtime-harness")]
pub(in crate::engine) use misc::write_chunk_bulk;
#[cfg(feature = "playback-runtime-harness")]
pub(in crate::engine) use playback_state::{PlaybackState, read_ring_buffer};
use runtime::run_playback_thread;

#[cfg(test)]
const PLAYBACK_RECONFIGURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Capacity of the playback command queue.
///
/// The manager is the only production sender and it serializes
/// transport commands through request-response waits, so outstanding
/// commands stay near one. Sixty-four slots (the GC-thread bound)
/// absorb bursts of conflatable state commands such as volume and
/// mute changes while capping the memory a flooding sender can pin.
/// Overflow is rejected with an error, never queued silently.
pub(super) const PLAYBACK_COMMAND_CAPACITY: usize = 64;

/// How long a `Shutdown` send may wait for a free slot before failing.
///
/// The playback worker polls its command queue between frames and
/// ring-buffer waits, so a healthy worker frees a slot quickly; one
/// second bounds the wait when the worker is wedged, after which the
/// error surfaces and the join timeout bounds the rest.
const PLAYBACK_SHUTDOWN_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Playback thread handle
pub struct PlaybackThread {
    command_tx: crossbeam::channel::Sender<PlaybackCommand>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pending_stop_acks: PendingStopAcks,
    exit_status: WorkerExitStatus,
    /// Wrapper-held clone of the runtime's shared output-peak atomic.
    ///
    /// Created here and passed into the runtime (which shares it with every
    /// rebuild via `new_sharing_meters`), so the manager can fold the
    /// residual peak after a worker death even though the runtime is gone.
    retained_output_peak_bits: Arc<AtomicU32>,
    #[cfg(feature = "test-util")]
    lab_pcm_probe: Option<Arc<crate::lab_pcm::LabPcmProbe>>,
}

impl PlaybackThread {
    #[cfg(test)]
    pub(in crate::engine) fn command_probe() -> (Self, crossbeam::channel::Receiver<PlaybackCommand>) {
        let (command_tx, command_rx) = crossbeam::channel::bounded(PLAYBACK_COMMAND_CAPACITY);
        (
            Self {
                command_tx,
                thread_handle: None,
                pending_stop_acks: PendingStopAcks::default(),
                exit_status: WorkerExitStatus::new(),
                retained_output_peak_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
                #[cfg(feature = "test-util")]
                lab_pcm_probe: None,
            },
            command_rx,
        )
    }

    /// Create and start the playback thread
    #[allow(
        clippy::too_many_arguments,
        reason = "constructor mirrors run_playback_thread argument list"
    )]
    pub fn new(
        message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
        event_tx: impl Into<super::EventSender>,
        sample_rate: u32,
        buffer_ms: u32,
        channels: usize,
        frame_size: usize,
        output_device: Option<String>,
        recycle_tx: SyncSender<Vec<f32>>,
        allow_virtual_output: bool,
        output_access: OutputAccessMode,
    ) -> Result<Self, String> {
        Self::new_with_sink(
            message_rx,
            event_tx,
            sample_rate,
            buffer_ms,
            channels,
            frame_size,
            output_device,
            recycle_tx,
            allow_virtual_output,
            output_access,
            SinkType::Cpal,
        )
    }

    /// Start the same processing consumer with an explicitly selected output backend.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn new_with_sink(
        message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
        event_tx: impl Into<super::EventSender>,
        sample_rate: u32,
        buffer_ms: u32,
        channels: usize,
        frame_size: usize,
        output_device: Option<String>,
        recycle_tx: SyncSender<Vec<f32>>,
        allow_virtual_output: bool,
        output_access: OutputAccessMode,
        sink_type: SinkType,
    ) -> Result<Self, String> {
        let event_tx = event_tx.into();
        let (command_tx, command_rx) = crossbeam::channel::bounded(PLAYBACK_COMMAND_CAPACITY);
        let (startup_tx, startup_rx) = std::sync::mpsc::sync_channel(1);
        let exit_status = WorkerExitStatus::new();
        let worker_exit_status = exit_status.clone();
        // Wrapper-created meter atomics, shared with the runtime so the
        // wrapper retains the peak past thread exit for the death fold.
        let shared_output_peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let retained_output_peak_bits = Arc::clone(&shared_output_peak_bits);
        let shared_clipped_sample_count = Arc::new(std::sync::atomic::AtomicU64::new(0));

        #[cfg(feature = "test-util")]
        let lab_pcm_probe = sink_type.uses_lab_output().then(|| {
            sink_type
                .test_output_probe()
                .unwrap_or_else(|| Arc::new(crate::lab_pcm::LabPcmProbe::default()))
        });
        #[cfg(feature = "test-util")]
        let runtime_probe = lab_pcm_probe.clone();

        let thread_handle = std::thread::Builder::new()
            .name("playback".to_string())
            .spawn(move || {
                let error_tx = event_tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_playback_thread(
                        message_rx,
                        command_rx,
                        event_tx,
                        sample_rate,
                        buffer_ms,
                        channels,
                        frame_size,
                        output_device,
                        recycle_tx,
                        allow_virtual_output,
                        output_access,
                        sink_type,
                        shared_output_peak_bits,
                        shared_clipped_sample_count,
                        #[cfg(feature = "test-util")]
                        runtime_probe,
                        startup_tx,
                    )
                }));
                match &result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::error!("[Playback Thread] Error: {e}");
                        send_playback_event(
                            &error_tx,
                            ThreadEvent::ProcessingError(format!("Playback thread error: {e}")),
                            "thread error",
                        );
                    }
                    Err(_) => {
                        log::error!("[Playback Thread] Panicked");
                        send_playback_event(
                            &error_tx,
                            ThreadEvent::ThreadPanic("playback".to_string()),
                            "thread panic",
                        );
                    }
                }
                record_worker_exit(&worker_exit_status, &result);
            })
            .map_err(|e| format!("Failed to spawn playback thread: {e}"))?;

        match startup_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                command_tx,
                thread_handle: Some(thread_handle),
                pending_stop_acks: PendingStopAcks::default(),
                exit_status,
                retained_output_peak_bits,
                #[cfg(feature = "test-util")]
                lab_pcm_probe,
            }),
            Ok(Err(err)) => {
                let _ = thread_handle.join();
                Err(err)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread_handle.join();
                Err("Playback thread exited during startup".to_string())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                drop(command_tx);
                if super::join_timeout(thread_handle, std::time::Duration::from_secs(1)).is_err() {
                    log::warn!(
                        "[Playback Thread] Startup timed out and worker did not exit within 1s; leaving it detached"
                    );
                }
                Err("Playback thread startup timed out after 10s".to_string())
            }
        }
    }

    #[cfg(feature = "test-util")]
    pub(in crate::engine) fn lab_pcm_probe(&self) -> Option<Arc<crate::lab_pcm::LabPcmProbe>> {
        self.lab_pcm_probe.clone()
    }

    /// Send a command to the playback thread
    pub fn send_command(&self, command: PlaybackCommand) -> Result<(), String> {
        #[cfg(feature = "test-util")]
        if matches!(command, PlaybackCommand::Mute(_))
            && let Some(probe) = &self.lab_pcm_probe
        {
            probe.record_mute_request();
        }
        if matches!(command, PlaybackCommand::Shutdown) {
            // Shutdown is a one-shot command: wait briefly for a free
            // slot instead of silently dropping it on a full queue.
            return self
                .command_tx
                .send_timeout(command, PLAYBACK_SHUTDOWN_SEND_TIMEOUT)
                .map_err(|e| match e {
                    crossbeam::channel::SendTimeoutError::Timeout(_) => format!(
                        "Failed to send command: timed out delivering playback shutdown command after {PLAYBACK_SHUTDOWN_SEND_TIMEOUT:?}"
                    ),
                    crossbeam::channel::SendTimeoutError::Disconnected(_) => {
                        "Failed to send command: sending on a disconnected channel".to_string()
                    }
                });
        }
        self.command_tx.try_send(command).map_err(|e| match e {
            crossbeam::channel::TrySendError::Full(_) => format!(
                "Failed to send command: playback command queue full (capacity {PLAYBACK_COMMAND_CAPACITY})"
            ),
            crossbeam::channel::TrySendError::Disconnected(_) => {
                "Failed to send command: sending on a disconnected channel".to_string()
            }
        })
    }

    /// Stash a Stop acknowledgment receiver for late collection.
    #[cfg(test)]
    pub(in crate::engine) fn stash_pending_stop_ack(
        &mut self,
        receiver: crossbeam::channel::Receiver<PlaybackStopAck>,
    ) {
        self.pending_stop_acks.push(receiver);
    }

    /// Fold arrived late Stop acknowledgments into shared state.
    ///
    /// Called on Stop and on every manager tick; non-blocking.
    /// Stores only when a record actually folded.
    #[cfg(test)]
    pub(in crate::engine) fn collect_ready_stop_acks(
        &mut self,
        state: &Arc<ArcSwap<AudioEngineState>>,
    ) {
        if self.pending_stop_acks.is_empty() {
            return;
        }
        let mut new_state = (**state.load()).clone();
        if self.pending_stop_acks.collect_ready(&mut new_state) > 0 {
            state.store(Arc::new(new_state));
        }
    }

    #[cfg(test)]
    pub(in crate::engine) fn reconfigure(
        &self,
        sample_rate: u32,
        channels: usize,
    ) -> Result<PlaybackConfiguration, String> {
        let ticket = HostUpdateTicket::new();
        let (request, reply_rx) = PlaybackReconfigureRequest::one_shot(
            PlaybackConfiguration {
                output_generation: 0,
                sample_rate,
                channels,
            },
            ticket.clone(),
        );
        self.send_command(PlaybackCommand::Reconfigure(request))?;

        match reply_rx.recv_timeout(PLAYBACK_RECONFIGURE_TIMEOUT) {
            Ok(result) => result,
            Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                Err("Playback reconfiguration reply channel disconnected".to_string())
            }
            Err(crossbeam::channel::RecvTimeoutError::Timeout) if ticket.cancel() => Err(format!(
                "Playback reconfiguration timed out and was cancelled before installation after {}ms",
                PLAYBACK_RECONFIGURE_TIMEOUT.as_millis()
            )),
            Err(crossbeam::channel::RecvTimeoutError::Timeout) => loop {
                match reply_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(result) => break result,
                    Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                        break Err("Playback reconfiguration worker exited before replying"
                            .to_string());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) if self.is_finished() => {
                        break Err("Playback reconfiguration worker stopped before replying"
                            .to_string());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => {}
                }
            },
        }
    }

    /// Whether the worker has stopped before the manager requested shutdown.
    pub fn is_finished(&self) -> bool {
        self.thread_handle
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
    }

    /// Load the recorded exit disposition (`None` means slot corruption).
    pub(crate) fn exit_status(&self) -> Option<WorkerExit> {
        self.exit_status.load()
    }

    /// Clone the wrapper-retained shared output-peak atomic.
    ///
    /// The runtime accumulates into this same atomic on every path (initial
    /// stream and all rebuilds), so the clone stays valid past thread exit
    /// for the worker-death residual fold.
    pub(crate) fn retained_output_peak_bits(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.retained_output_peak_bits)
    }

    /// Shutdown the playback thread
    pub fn shutdown(&mut self) {
        if let Err(e) = self.send_command(PlaybackCommand::Shutdown) {
            log::trace!("[Playback Thread] Shutdown command receiver dropped: {e}");
        }
        if let Some(handle) = self.thread_handle.take()
            && super::join_timeout(handle, std::time::Duration::from_secs(5)).is_err()
        {
            log::warn!("[Playback Thread] Shutdown join timed out; thread left detached");
        }
    }
}

impl Drop for PlaybackThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

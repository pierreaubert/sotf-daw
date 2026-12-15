#[cfg(target_os = "ios")]
use super::super::worker_death::record_worker_exit;
use super::super::worker_death::{WorkerExit, WorkerExitStatus};
#[cfg(test)]
use super::super::{
    AudioEngineState, HostUpdateTicket, PlaybackConfiguration, PlaybackReconfigureRequest,
    PlaybackStopAck,
};
use super::super::{PendingStopAcks, PlaybackCommand};
#[cfg(target_os = "ios")]
use super::super::{ProcessingMessage, ThreadEvent};
#[cfg(target_os = "ios")]
use super::audio_unit_handle::run_playback_ios;
#[cfg(test)]
use arc_swap::ArcSwap;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
#[cfg(target_os = "ios")]
use std::sync::mpsc::SyncSender;

/// Capacity of the playback command queue. Mirrors the desktop
/// playback thread: the manager is the only production sender and it
/// serializes transport commands, so overflow is rejected with an
/// error instead of growing without bound.
const PLAYBACK_COMMAND_CAPACITY: usize = 64;

/// How long a `Shutdown` send may wait for a free slot before failing.
/// Bounds the wait when the feeder is wedged; the join timeout then
/// bounds the rest of shutdown.
const PLAYBACK_SHUTDOWN_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

pub struct PlaybackThread {
    pub(super) command_tx: crossbeam::channel::Sender<PlaybackCommand>,
    pub(super) thread_handle: Option<std::thread::JoinHandle<()>>,
    pub(super) pending_stop_acks: PendingStopAcks,
    pub(super) exit_status: WorkerExitStatus,
    /// Wrapper-held clone of the feeder's shared output-peak atomic.
    ///
    /// Created here and shared into the feeder state (which has no
    /// rebuild paths, so one share lasts forever), so the manager can
    /// fold the residual peak after a worker death even though the
    /// feeder is gone. Desktop `PlaybackThread` mirror.
    pub(super) retained_output_peak_bits: Arc<AtomicU32>,
}

impl PlaybackThread {
    #[cfg(all(feature = "test-util", target_os = "ios"))]
    pub(in crate::engine) fn lab_pcm_probe(&self) -> Option<Arc<crate::lab_pcm::LabPcmProbe>> {
        None
    }

    #[cfg(target_os = "ios")]
    pub fn new(
        message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
        event_tx: impl Into<super::super::EventSender>,
        sample_rate: u32,
        buffer_ms: u32,
        channels: usize,
        frame_size: usize,
        _output_device: Option<String>,
        recycle_tx: SyncSender<Vec<f32>>,
        _allow_virtual_output: bool,
        _output_access: crate::OutputAccessMode,
    ) -> Result<Self, String> {
        let event_tx = event_tx.into();
        let (command_tx, command_rx) = crossbeam::channel::bounded(PLAYBACK_COMMAND_CAPACITY);
        let exit_status = WorkerExitStatus::new();
        let worker_exit_status = exit_status.clone();
        // Wrapper-created peak atomic, shared with the feeder state so
        // the wrapper retains the peak past thread exit for the death
        // fold (desktop mirror; no stub rebuild paths exist).
        let shared_output_peak_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let retained_output_peak_bits = Arc::clone(&shared_output_peak_bits);

        let thread_handle = std::thread::Builder::new()
            .name("playback-ios".to_string())
            .spawn(move || {
                let error_tx = event_tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_playback_ios(
                        message_rx,
                        command_rx,
                        event_tx,
                        sample_rate,
                        buffer_ms,
                        channels,
                        frame_size,
                        recycle_tx,
                        shared_output_peak_bits,
                    )
                }));
                match &result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        log::error!("[Playback Thread iOS] Error: {error}");
                        error_tx
                            .try_send(ThreadEvent::ProcessingError(format!(
                                "iOS playback error: {error}"
                            )))
                            .ok();
                    }
                    Err(_) => {
                        log::error!("[Playback Thread iOS] Panicked");
                        error_tx
                            .try_send(ThreadEvent::ThreadPanic("playback-ios".to_string()))
                            .ok();
                    }
                }
                record_worker_exit(&worker_exit_status, &result);
            })
            .map_err(|e| format!("Failed to spawn playback thread: {}", e))?;

        Ok(Self {
            command_tx,
            thread_handle: Some(thread_handle),
            pending_stop_acks: PendingStopAcks::default(),
            exit_status,
            retained_output_peak_bits,
        })
    }

    /// Desktop constructor parity: iOS has a single CoreAudio sink, so the
    /// selected sink is accepted and ignored (as `new` already ignores the
    /// device/access parameters).
    #[cfg(target_os = "ios")]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn new_with_sink(
        message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
        event_tx: impl Into<super::super::EventSender>,
        sample_rate: u32,
        buffer_ms: u32,
        channels: usize,
        frame_size: usize,
        output_device: Option<String>,
        recycle_tx: SyncSender<Vec<f32>>,
        allow_virtual_output: bool,
        output_access: crate::OutputAccessMode,
        _sink_type: crate::SinkType,
    ) -> Result<Self, String> {
        Self::new(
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
        )
    }

    pub fn send_command(&self, command: PlaybackCommand) -> Result<(), String> {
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
    #[allow(dead_code)]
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
        self.await_reply(reply_rx, ticket)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn await_reply(
        &self,
        reply_rx: crossbeam::channel::Receiver<Result<PlaybackConfiguration, String>>,
        ticket: HostUpdateTicket,
    ) -> Result<PlaybackConfiguration, String> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        match reply_rx.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                Err("iOS playback reconfiguration reply channel disconnected".to_string())
            }
            Err(crossbeam::channel::RecvTimeoutError::Timeout) if ticket.cancel() => Err(
                "iOS playback reconfiguration timed out and was cancelled before completion"
                    .to_string(),
            ),
            Err(crossbeam::channel::RecvTimeoutError::Timeout) => loop {
                match reply_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(result) => break result,
                    Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                        break Err("iOS playback worker exited before replying".to_string());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) if self.is_finished() => {
                        break Err("iOS playback worker stopped before replying".to_string());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => {}
                }
            },
        }
    }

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
    /// The feeder accumulates into this same atomic for its whole
    /// life (no rebuild paths), so the clone stays valid past thread
    /// exit for the worker-death residual fold. Desktop mirror.
    pub(crate) fn retained_output_peak_bits(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.retained_output_peak_bits)
    }

    pub fn shutdown(&mut self) {
        self.send_command(PlaybackCommand::Shutdown).ok();
        if let Some(handle) = self.thread_handle.take()
            && super::super::join_timeout(handle, std::time::Duration::from_secs(5)).is_err()
        {
            log::warn!("[Playback Thread iOS] Shutdown join timed out; thread left detached");
        }
    }
}

impl Drop for PlaybackThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

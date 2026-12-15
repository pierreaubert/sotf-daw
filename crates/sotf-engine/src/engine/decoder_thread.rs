use super::worker_death::{WorkerExit, WorkerExitStatus, record_worker_exit};
use super::{DecoderAsyncError, DecoderCommand, DecoderMessage, DecoderResponse, ThreadEvent};
use crate::DsdOutputMode;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

mod consts;
pub mod decoder_kernel;
mod decoder_state;
mod hal_input_guard_trip;
mod misc;
mod sample_queue;
#[cfg(test)]
mod tests;
mod types;

#[allow(unused_imports)]
pub(in crate::engine) use decoder_kernel::{DecoderAction, DecoderInput, DecoderKernel, DecoderSession};
use types::run_decoder_thread;

const DECODER_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Capacity of the decoder command queue.
///
/// The manager is the only production sender and it issues commands
/// sequentially, waiting for each response before the next load-bearing
/// command, so outstanding commands stay near one. Sixty-four slots
/// (the GC-thread bound) absorb bursts of fire-and-forget commands such
/// as seek spam while capping the memory a wedged or flooding sender
/// can pin. Overflow is rejected with an error, never queued silently.
pub(super) const DECODER_COMMAND_CAPACITY: usize = 64;

/// How long a `Shutdown` send may wait for a free slot before failing.
///
/// The decoder drains one command between frames, so a healthy worker
/// frees a slot almost immediately; one second is ample headroom and
/// bounds the wait when the worker is wedged. A timed-out shutdown
/// still surfaces as an error and the join timeout bounds the rest.
const DECODER_SHUTDOWN_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Decoder thread handle
pub struct DecoderThread {
    command_tx: crossbeam::channel::Sender<DecoderCommand>,
    response_inbox: Mutex<DecoderResponseInbox>,
    next_request_id: AtomicU64,
    cancelled_attempt_through: Arc<AtomicU64>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    async_error_rx: crossbeam::channel::Receiver<DecoderAsyncError>,
    exit_status: WorkerExitStatus,
}

struct DecoderResponseInbox {
    rx: crossbeam::channel::Receiver<DecoderResponse>,
    pending: VecDeque<u64>,
    buffered: HashMap<u64, DecoderResponse>,
    abandoned: HashSet<u64>,
}

impl DecoderThread {
    #[cfg(test)]
    pub(in crate::engine) fn command_probe()
    -> (Self, crossbeam::channel::Receiver<DecoderCommand>) {
        let (command_tx, command_rx) = crossbeam::channel::bounded(DECODER_COMMAND_CAPACITY);
        let (_response_tx, response_rx) = crossbeam::channel::unbounded();
        let (_async_error_tx, async_error_rx) = crossbeam::channel::unbounded();
        (
            Self {
                command_tx,
                response_inbox: Mutex::new(DecoderResponseInbox {
                    rx: response_rx,
                    pending: VecDeque::new(),
                    buffered: HashMap::new(),
                    abandoned: HashSet::new(),
                }),
                next_request_id: AtomicU64::new(1),
                cancelled_attempt_through: Arc::new(AtomicU64::new(0)),
                thread_handle: None,
                async_error_rx,
                exit_status: WorkerExitStatus::new(),
            },
            command_rx,
        )
    }

    /// Create and start the decoder thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the decoder worker thread cannot be spawned.
    pub fn new(
        message_tx: crossbeam::channel::Sender<DecoderMessage>,
        event_tx: impl Into<super::EventSender>,
        target_sample_rate: u32,
        frame_size: usize,
        recycle_rx: Receiver<Vec<f32>>,
        dsd_output: DsdOutputMode,
    ) -> Result<Self, String> {
        let event_tx = event_tx.into();
        let (command_tx, command_rx) = crossbeam::channel::bounded(DECODER_COMMAND_CAPACITY);
        let (response_tx, response_rx) = crossbeam::channel::unbounded();
        // Reliable async-error channel (unbounded: send never blocks;
        // production is bounded — one error stops its phase, and
        // resumption needs a new attempt). The worker loop owns the
        // sender; the manager tick drains the receiver. Worker
        // thread only — never an audio callback.
        let (async_error_tx, async_error_rx) = crossbeam::channel::unbounded();
        let exit_status = WorkerExitStatus::new();
        let worker_exit_status = exit_status.clone();
        let cancelled_attempt_through = Arc::new(AtomicU64::new(0));
        let worker_cancelled_attempt_through = Arc::clone(&cancelled_attempt_through);

        let thread_handle = std::thread::Builder::new()
            .name("decoder".to_string())
            .spawn(move || {
                let error_tx = event_tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_decoder_thread(
                        message_tx,
                        command_rx,
                        response_tx,
                        event_tx,
                        target_sample_rate,
                        frame_size,
                        recycle_rx,
                        dsd_output,
                        async_error_tx,
                        worker_cancelled_attempt_through,
                    )
                }));
                match &result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::error!("[Decoder Thread] Error: {e}");
                        let _ = error_tx.try_send(ThreadEvent::DecoderError(format!(
                            "Decoder thread exited with an error: {e}"
                        )));
                    }
                    Err(_) => {
                        log::error!("[Decoder Thread] Panicked");
                        let _ = error_tx.try_send(ThreadEvent::ThreadPanic("decoder".to_string()));
                    }
                }
                record_worker_exit(&worker_exit_status, &result);
            })
            .map_err(|e| format!("Failed to spawn decoder thread: {e}"))?;

        Ok(Self {
            command_tx,
            response_inbox: Mutex::new(DecoderResponseInbox {
                rx: response_rx,
                pending: VecDeque::new(),
                buffered: HashMap::new(),
                abandoned: HashSet::new(),
            }),
            next_request_id: AtomicU64::new(1),
            cancelled_attempt_through,
            thread_handle: Some(thread_handle),
            async_error_rx,
            exit_status,
        })
    }

    /// Drain pending async decoder failures without blocking.
    ///
    /// Thin transport: staleness selection and application live in
    /// the manager helpers (pure over the drained vec — see
    /// `select_current_decoder_errors`), so this stays untestable
    /// wiring by design (no `ManagerContext` double exists).
    pub(in crate::engine) fn drain_async_errors(&self) -> Vec<DecoderAsyncError> {
        self.async_error_rx.try_iter().collect()
    }

    /// Selectable receiver for reliable async decoder failures.
    pub(in crate::engine) fn async_error_receiver(
        &self,
    ) -> &crossbeam::channel::Receiver<DecoderAsyncError> {
        &self.async_error_rx
    }

    /// Clone the raw reply receiver for reactive `crossbeam::channel::select!` loops.
    pub(in crate::engine) fn reply_receiver(&self) -> crossbeam::channel::Receiver<DecoderResponse> {
        self.response_inbox
            .lock()
            .expect("decoder response inbox lock")
            .rx
            .clone()
    }

    /// Pair a raw response pulled via `reply_receiver()` with its FIFO request ID,
    /// discarding responses whose request was already abandoned.
    pub(in crate::engine) fn accept_raw_response(
        &self,
        response: DecoderResponse,
    ) -> Option<(u64, DecoderResponse)> {
        let mut inbox = self.response_inbox.lock().ok()?;
        let Some(response_id) = inbox.pending.pop_front() else {
            log::warn!("[Decoder Thread] Received an acknowledgement with no pending request");
            return None;
        };
        if inbox.abandoned.remove(&response_id) {
            return None;
        }
        Some((response_id, response))
    }

    /// Send a command to the decoder thread
    pub fn send_command(&self, command: DecoderCommand) -> Result<u64, String> {
        let expects_response = !matches!(
            command,
            DecoderCommand::StartSilentSource(_)
                | DecoderCommand::StartCaptureSource(..)
                | DecoderCommand::Shutdown
        );
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let is_shutdown = matches!(command, DecoderCommand::Shutdown);
        let mut inbox = self
            .response_inbox
            .lock()
            .map_err(|e| format!("Failed to lock decoder response inbox: {e}"))?;
        match self.command_tx.try_send(command) {
            Ok(()) => {}
            Err(crossbeam::channel::TrySendError::Full(command)) if is_shutdown => {
                // Shutdown expects no response, so no pending entry is
                // owed. Release the inbox lock before waiting for a
                // slot, then deliver with a bounded wait instead of
                // silently dropping the one-shot command.
                drop(inbox);
                return self
                    .command_tx
                    .send_timeout(command, DECODER_SHUTDOWN_SEND_TIMEOUT)
                    .map(|()| request_id)
                    .map_err(|e| match e {
                        crossbeam::channel::SendTimeoutError::Timeout(_) => format!(
                            "Failed to send command: timed out delivering decoder shutdown command after {DECODER_SHUTDOWN_SEND_TIMEOUT:?}"
                        ),
                        crossbeam::channel::SendTimeoutError::Disconnected(_) => {
                            "Failed to send command: sending on a disconnected channel".to_string()
                        }
                    });
            }
            Err(crossbeam::channel::TrySendError::Full(_)) => {
                return Err(format!(
                    "Failed to send command: decoder command queue full (capacity {DECODER_COMMAND_CAPACITY})"
                ));
            }
            Err(crossbeam::channel::TrySendError::Disconnected(_)) => {
                return Err("Failed to send command: sending on a disconnected channel".to_string());
            }
        }
        if expects_response {
            inbox.pending.push_back(request_id);
        }
        Ok(request_id)
    }

    pub fn recv_response_for(
        &self,
        request_id: u64,
        timeout: std::time::Duration,
    ) -> Result<DecoderResponse, std::sync::mpsc::RecvTimeoutError> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inbox = self
            .response_inbox
            .lock()
            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)?;
        if let Some(response) = inbox.buffered.remove(&request_id) {
            return Ok(response);
        }

        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let response = if remaining.is_zero() {
                match inbox.rx.try_recv() {
                    Ok(r) => r,
                    Err(crossbeam::channel::TryRecvError::Empty) => {
                        return Err(std::sync::mpsc::RecvTimeoutError::Timeout);
                    }
                    Err(crossbeam::channel::TryRecvError::Disconnected) => {
                        return Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
                    }
                }
            } else {
                inbox.rx.recv_timeout(remaining).map_err(|err| match err {
                    crossbeam::channel::RecvTimeoutError::Timeout => {
                        std::sync::mpsc::RecvTimeoutError::Timeout
                    }
                    crossbeam::channel::RecvTimeoutError::Disconnected => {
                        std::sync::mpsc::RecvTimeoutError::Disconnected
                    }
                })?
            };
            let Some(response_id) = inbox.pending.pop_front() else {
                log::warn!("[Decoder Thread] Received an acknowledgement with no pending request");
                continue;
            };
            if inbox.abandoned.remove(&response_id) {
                continue;
            }
            if response_id == request_id {
                return Ok(response);
            }
            inbox.buffered.insert(response_id, response);
        }
    }

    pub fn try_recv_response_for(&self, request_id: u64) -> Option<DecoderResponse> {
        let mut inbox = self.response_inbox.lock().ok()?;
        if let Some(response) = inbox.buffered.remove(&request_id) {
            return Some(response);
        }

        while let Ok(response) = inbox.rx.try_recv() {
            let Some(response_id) = inbox.pending.pop_front() else {
                log::warn!("[Decoder Thread] Received an acknowledgement with no pending request");
                continue;
            };
            if inbox.abandoned.remove(&response_id) {
                continue;
            }
            if response_id == request_id {
                return Some(response);
            }
            inbox.buffered.insert(response_id, response);
        }
        None
    }

    pub fn abandon_request(&self, request_id: u64) {
        if let Ok(mut inbox) = self.response_inbox.lock() {
            inbox.buffered.remove(&request_id);
            if inbox.pending.contains(&request_id) {
                inbox.abandoned.insert(request_id);
            }
        }
    }

    /// Prevent a timed-out open from becoming an active decoder after its
    /// manager transaction has already failed.
    pub(in crate::engine) fn cancel_decode_attempt(&self, attempt: u64) {
        self.cancelled_attempt_through
            .fetch_max(attempt, Ordering::Release);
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

    /// Shutdown the decoder thread
    pub fn shutdown(&mut self) {
        self.shutdown_with_timeout(DECODER_SHUTDOWN_TIMEOUT);
    }

    fn shutdown_with_timeout(&mut self, timeout: std::time::Duration) {
        self.send_command(DecoderCommand::Shutdown).ok();
        if let Some(handle) = self.thread_handle.take()
            && super::join_timeout(handle, timeout).is_err()
        {
            log::warn!(
                "[Decoder Thread] Shutdown join timed out after {timeout:?}; thread left detached"
            );
        }
    }
}

impl Drop for DecoderThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

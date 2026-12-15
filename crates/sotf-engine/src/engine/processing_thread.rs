use super::worker_death::{WorkerExit, WorkerExitStatus, record_worker_exit};
use super::{
    DecoderMessage, ProcessingCommand, ProcessingMessage, ProcessingResponse, ThreadEvent,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

mod build;
mod isolated;
mod misc;
pub mod processing_kernel;
mod processing_state;
#[cfg(test)]
mod tests;

pub use build::*;
#[allow(unused_imports)]
pub(in crate::engine) use processing_kernel::{
    BlockPlan, HostTransitionState, ProcessingAction, ProcessingInput, ProcessingKernel,
};

use processing_state::run_processing_thread;

#[derive(Debug)]
pub(super) struct ProcessingRequest {
    pub(super) id: u64,
    pub(super) command: ProcessingCommand,
    pub(super) ticket: ProcessingCommandTicket,
}

pub(super) struct ProcessingReply {
    pub(super) id: u64,
    pub(super) response: ProcessingResponse,
}

/// Capacity of the processing command queue.
///
/// The manager is the only production sender and it waits for a
/// response to every load-bearing command (host commits, parameter
/// changes, volume sync) before issuing the next one, so outstanding
/// commands stay near one. Sixty-four slots (the GC-thread bound)
/// absorb fire-and-forget bursts such as the periodic isolated-worker
/// poll while capping queued heavyweight host updates. Overflow is
/// rejected with an error, never queued silently.
pub(super) const PROCESSING_COMMAND_CAPACITY: usize = 64;

/// How long a `Shutdown` send may wait for a free slot before failing.
///
/// The processing worker drains queued commands before reading each
/// audio frame, so a healthy worker frees a slot within one block;
/// one second bounds the wait when the worker is wedged, after which
/// the error surfaces and the join timeout bounds the rest.
const PROCESSING_SHUTDOWN_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

const PROCESSING_REQUEST_PENDING: u8 = 0;
const PROCESSING_REQUEST_CLAIMED: u8 = 1;
const PROCESSING_REQUEST_CANCELLED: u8 = 2;

#[derive(Clone, Debug)]
pub(super) struct ProcessingCommandTicket(Arc<AtomicU8>);

impl ProcessingCommandTicket {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU8::new(PROCESSING_REQUEST_PENDING)))
    }

    pub(super) fn try_claim(&self) -> bool {
        self.0
            .compare_exchange(
                PROCESSING_REQUEST_PENDING,
                PROCESSING_REQUEST_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn cancel(&self) -> bool {
        match self.0.compare_exchange(
            PROCESSING_REQUEST_PENDING,
            PROCESSING_REQUEST_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(PROCESSING_REQUEST_CANCELLED) => true,
            Err(PROCESSING_REQUEST_CLAIMED) => false,
            Err(_) => false,
        }
    }
}

struct ProcessingResponseInbox {
    rx: crossbeam::channel::Receiver<ProcessingReply>,
    buffered: HashMap<u64, ProcessingResponse>,
    abandoned: HashSet<u64>,
}

/// Processing thread handle
pub struct ProcessingThread {
    command_tx: crossbeam::channel::Sender<ProcessingRequest>,
    response_inbox: Mutex<ProcessingResponseInbox>,
    request_tickets: Mutex<HashMap<u64, ProcessingCommandTicket>>,
    next_request_id: AtomicU64,
    quarantined: AtomicBool,
    thread_handle: Option<std::thread::JoinHandle<()>>,
    host_generation: Arc<AtomicU64>,
    exit_status: WorkerExitStatus,
}

impl ProcessingThread {
    #[cfg(test)]
    pub(in crate::engine) fn command_probe() -> (Self, crossbeam::channel::Receiver<ProcessingRequest>) {
        let (processing, commands, _replies) = Self::response_probe();
        (processing, commands)
    }

    #[cfg(test)]
    pub(in crate::engine) fn response_probe() -> (
        Self,
        crossbeam::channel::Receiver<ProcessingRequest>,
        crossbeam::channel::Sender<ProcessingReply>,
    ) {
        let (command_tx, command_rx) = crossbeam::channel::bounded(PROCESSING_COMMAND_CAPACITY);
        let (response_tx, response_rx) = crossbeam::channel::unbounded();
        (
            Self {
                command_tx,
                response_inbox: Mutex::new(ProcessingResponseInbox {
                    rx: response_rx,
                    buffered: HashMap::new(),
                    abandoned: HashSet::new(),
                }),
                request_tickets: Mutex::new(HashMap::new()),
                next_request_id: AtomicU64::new(1),
                quarantined: AtomicBool::new(false),
                thread_handle: None,
                host_generation: Arc::new(AtomicU64::new(0)),
                exit_status: WorkerExitStatus::new(),
            },
            command_rx,
            response_tx,
        )
    }

    /// Create and start the processing thread
    #[allow(clippy::too_many_arguments)] // thread constructor takes many channel endpoints
    pub(in crate::engine) fn new(
        decoder_rx: crossbeam::channel::Receiver<DecoderMessage>,
        message_tx: crossbeam::channel::Sender<ProcessingMessage>,
        event_tx: impl Into<super::EventSender>,
        sample_rate: u32,
        channels: usize,
        plugin_data_cache: super::PluginDataCache,
        gc_tx: super::GcSender,
        recycle_rx: Receiver<Vec<f32>>,
        decoder_recycle_tx: SyncSender<Vec<f32>>,
        #[cfg(feature = "streaming")] network_stream_tap: Option<sotf_streaming::PcmStreamHandle>,
    ) -> Result<Self, String> {
        let event_tx = event_tx.into();
        let (command_tx, command_rx) = crossbeam::channel::bounded(PROCESSING_COMMAND_CAPACITY);
        let (response_tx, response_rx) = crossbeam::channel::unbounded();
        let host_generation = Arc::new(AtomicU64::new(0));
        let processing_host_generation = Arc::clone(&host_generation);
        // Settle the initial empty host here, on the caller's control
        // thread, so the worker starts from a built graph even when no
        // initial chain is ever committed.
        let initial_host = processing_state::settled_empty_host(channels, sample_rate)?;
        let exit_status = WorkerExitStatus::new();
        let worker_exit_status = exit_status.clone();

        let thread_handle = std::thread::Builder::new()
            .name("processing".to_string())
            .spawn(move || {
                let error_tx = event_tx.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_processing_thread(
                        decoder_rx,
                        message_tx,
                        command_rx,
                        response_tx,
                        event_tx,
                        sample_rate,
                        channels,
                        initial_host,
                        plugin_data_cache,
                        gc_tx,
                        recycle_rx,
                        decoder_recycle_tx,
                        processing_host_generation,
                        #[cfg(feature = "streaming")]
                        network_stream_tap,
                    )
                }));
                match &result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::error!("[Processing Thread] Error: {e}");
                        let _ = error_tx.try_send(ThreadEvent::ProcessingError(format!(
                            "Processing thread exited with an error: {e}"
                        )));
                    }
                    Err(_) => {
                        log::error!("[Processing Thread] Panicked");
                        let _ =
                            error_tx.try_send(ThreadEvent::ThreadPanic("processing".to_string()));
                    }
                }
                record_worker_exit(&worker_exit_status, &result);
            })
            .map_err(|e| format!("Failed to spawn processing thread: {e}"))?;

        Ok(Self {
            command_tx,
            response_inbox: Mutex::new(ProcessingResponseInbox {
                rx: response_rx,
                buffered: HashMap::new(),
                abandoned: HashSet::new(),
            }),
            request_tickets: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            quarantined: AtomicBool::new(false),
            thread_handle: Some(thread_handle),
            host_generation,
            exit_status,
        })
    }

    /// Send a command to the processing thread
    pub fn send_command(&self, command: ProcessingCommand) -> Result<u64, String> {
        if self.is_quarantined() && !matches!(command, ProcessingCommand::Shutdown) {
            return Err("Processing worker quarantined; recreate the engine".into());
        }
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let expects_response = matches!(
            command,
            ProcessingCommand::CommitHostUpdate(_)
                | ProcessingCommand::SetPlaybackVolume(_)
                | ProcessingCommand::SetParameter { .. }
                | ProcessingCommand::Bypass(_)
                | ProcessingCommand::GetPluginData(_)
        );
        let ticket = ProcessingCommandTicket::new();
        if expects_response {
            self.request_tickets
                .lock()
                .map_err(|e| format!("Failed to lock processing request tickets: {e}"))?
                .insert(id, ticket.clone());
        }
        let is_shutdown = matches!(command, ProcessingCommand::Shutdown);
        let request = ProcessingRequest {
            id,
            command,
            ticket,
        };
        let send_result = if is_shutdown {
            // Shutdown is a one-shot command: wait briefly for a free
            // slot instead of silently dropping it on a full queue.
            self.command_tx
                .send_timeout(request, PROCESSING_SHUTDOWN_SEND_TIMEOUT)
                .map_err(|e| match e {
                    crossbeam::channel::SendTimeoutError::Timeout(_) => format!(
                        "Failed to send command: timed out delivering processing shutdown command after {PROCESSING_SHUTDOWN_SEND_TIMEOUT:?}"
                    ),
                    crossbeam::channel::SendTimeoutError::Disconnected(_) => {
                        "Failed to send command: sending on a disconnected channel".to_string()
                    }
                })
        } else {
            self.command_tx.try_send(request).map_err(|e| match e {
                crossbeam::channel::TrySendError::Full(_) => format!(
                    "Failed to send command: processing command queue full (capacity {PROCESSING_COMMAND_CAPACITY})"
                ),
                crossbeam::channel::TrySendError::Disconnected(_) => {
                    "Failed to send command: sending on a disconnected channel".to_string()
                }
            })
        };
        if let Err(error) = send_result {
            if expects_response && let Ok(mut tickets) = self.request_tickets.lock() {
                tickets.remove(&id);
            }
            return Err(error);
        }
        Ok(id)
    }

    pub(in crate::engine) fn send_host_update(
        &self,
        update: super::PreparedHostUpdate,
    ) -> Result<(u64, u64, super::HostUpdateTicket), String> {
        let generation = self.host_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let update = update.with_generation(generation);
        let ticket = update.ticket();
        let request_id = self.send_command(ProcessingCommand::CommitHostUpdate(update))?;
        Ok((generation, request_id, ticket))
    }

    pub fn invalidate_host_update(&self, generation: u64) {
        let _ = self.host_generation.compare_exchange(
            generation,
            generation.saturating_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn recv_response_for(
        &self,
        request_id: u64,
        timeout: std::time::Duration,
    ) -> Result<ProcessingResponse, std::sync::mpsc::RecvTimeoutError> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inbox = self
            .response_inbox
            .lock()
            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)?;
        if let Some(response) = inbox.buffered.remove(&request_id) {
            if let Ok(mut tickets) = self.request_tickets.lock() {
                tickets.remove(&request_id);
            }
            return Ok(response);
        }

        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let reply = if remaining.is_zero() {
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
            if let Ok(mut tickets) = self.request_tickets.lock() {
                tickets.remove(&reply.id);
            }
            if inbox.abandoned.remove(&reply.id) {
                continue;
            }
            if reply.id == request_id {
                return Ok(reply.response);
            }
            inbox.buffered.insert(reply.id, reply.response);
        }
    }

    /// Clone the raw reply receiver for reactive `crossbeam::channel::select!` loops.
    pub(in crate::engine) fn reply_receiver(&self) -> crossbeam::channel::Receiver<ProcessingReply> {
        self.response_inbox
            .lock()
            .expect("processing response inbox lock")
            .rx
            .clone()
    }

    /// Filter a raw reply pulled via `reply_receiver()`, retiring its ticket and
    /// dropping replies whose request was already cancelled or abandoned.
    pub(in crate::engine) fn accept_raw_reply(
        &self,
        reply: ProcessingReply,
    ) -> Option<(u64, ProcessingResponse)> {
        if let Ok(mut tickets) = self.request_tickets.lock() {
            tickets.remove(&reply.id);
        }
        let mut inbox = self.response_inbox.lock().ok()?;
        if inbox.abandoned.remove(&reply.id) {
            return None;
        }
        Some((reply.id, reply.response))
    }

    pub fn try_recv_response_for(&self, request_id: u64) -> Option<ProcessingResponse> {
        let mut inbox = self.response_inbox.lock().ok()?;
        if let Some(response) = inbox.buffered.remove(&request_id) {
            if let Ok(mut tickets) = self.request_tickets.lock() {
                tickets.remove(&request_id);
            }
            return Some(response);
        }
        while let Ok(reply) = inbox.rx.try_recv() {
            if let Ok(mut tickets) = self.request_tickets.lock() {
                tickets.remove(&reply.id);
            }
            if inbox.abandoned.remove(&reply.id) {
                continue;
            }
            if reply.id == request_id {
                return Some(reply.response);
            }
            inbox.buffered.insert(reply.id, reply.response);
        }
        None
    }

    /// Cancel a request that processing has not claimed. Returns false once
    /// execution has started, in which case the caller must await its reply.
    pub fn cancel_request(&self, request_id: u64) -> bool {
        let cancelled = self
            .request_tickets
            .lock()
            .ok()
            .and_then(|tickets| tickets.get(&request_id).cloned())
            .is_none_or(|ticket| ticket.cancel());
        if cancelled && let Ok(mut inbox) = self.response_inbox.lock() {
            inbox.buffered.remove(&request_id);
            inbox.abandoned.insert(request_id);
        }
        cancelled
    }

    pub fn abandon_request(&self, request_id: u64) {
        if let Ok(mut inbox) = self.response_inbox.lock() {
            inbox.buffered.remove(&request_id);
            inbox.abandoned.insert(request_id);
        }
    }

    pub(in crate::engine) fn quarantine(&self) {
        self.quarantined.store(true, Ordering::Release);
    }

    pub(in crate::engine) fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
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

    /// Shutdown the processing thread
    pub fn shutdown(&mut self) {
        self.send_command(ProcessingCommand::Shutdown).ok();
        if let Some(handle) = self.thread_handle.take()
            && super::join_timeout(handle, std::time::Duration::from_secs(5)).is_err()
        {
            log::warn!("[Processing Thread] Shutdown join timed out; thread left detached");
        }
    }
}

impl Drop for ProcessingThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

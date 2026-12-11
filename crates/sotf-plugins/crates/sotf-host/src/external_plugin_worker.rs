//! Worker-side runner for isolated external plugins.
//!
//! This is the code shape the future subprocess will use: it opens the secure
//! shared-memory transport, copies each block into private buffers, invokes the
//! hosted plugin, and publishes the result back to the host.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixDatagram;

use crate::external_plugin_ipc::{
    PluginIpcControlRequest, PluginIpcControlResponse, PluginIpcRequest, SecurePluginSharedMemory,
    WorkerRequestOutcome,
};
use crate::parameters::Parameter;
use crate::plugin::{MidiEvent, ParameterEvent, Plugin, ProcessContext, TailLength};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalPluginWorkerStep {
    NoRequest,
    Controlled,
    Processed {
        sequence: u64,
        frames: usize,
    },
    /// A plugin returned an ordinary process error for this exact request.
    /// The worker stays alive but accepts no more audio until Reset succeeds.
    ProcessFailed {
        sequence: u64,
    },
}

pub struct ExternalPluginWorker {
    shared: SecurePluginSharedMemory,
    plugin: Box<dyn Plugin>,
    input_scratch: Vec<f32>,
    output_scratch: Vec<f32>,
    midi_scratch: Vec<MidiEvent>,
    parameter_scratch: Vec<ParameterEvent>,
    #[cfg(unix)]
    wake_socket: Option<UnixDatagram>,
    #[cfg(unix)]
    wake_path: std::path::PathBuf,
    parameters: Vec<Parameter>,
    reset_required: bool,
    #[cfg(test)]
    classification_hook: Option<Box<dyn FnOnce() + Send>>,
}

impl ExternalPluginWorker {
    pub fn open<P: AsRef<Path>>(path: P, plugin: Box<dyn Plugin>) -> Result<Self, String> {
        let shared = SecurePluginSharedMemory::open_existing(path).map_err(|err| {
            format!("failed to open external-plugin shared memory as worker: {err}")
        })?;
        Self::new(shared, plugin)
    }

    pub fn new(
        shared: SecurePluginSharedMemory,
        mut plugin: Box<dyn Plugin>,
    ) -> Result<Self, String> {
        let layout = shared.layout();
        let plugin_inputs = plugin.input_channels();
        let plugin_outputs = plugin.output_channels();
        if plugin_inputs != layout.input_channels as usize {
            return Err(format!(
                "worker plugin input channel mismatch: plugin has {plugin_inputs}, shared layout has {}",
                layout.input_channels
            ));
        }
        if plugin_outputs != layout.output_channels as usize {
            return Err(format!(
                "worker plugin output channel mismatch: plugin has {plugin_outputs}, shared layout has {}",
                layout.output_channels
            ));
        }
        plugin.refresh_control_thread_metadata();
        shared.publish_worker_latency_samples(plugin.latency_samples());
        shared.publish_worker_tail_length(plugin.tail_length());

        let max_input_samples = layout.max_frames as usize * layout.input_channels as usize;
        let max_output_samples = layout.max_frames as usize * layout.output_channels as usize;

        let parameters = plugin.parameters();
        #[cfg(unix)]
        let (wake_socket, wake_path) = {
            let wake_path = shared.path().with_extension("wake");
            let _ = std::fs::remove_file(&wake_path);
            let socket = UnixDatagram::bind(&wake_path).ok();
            (socket, wake_path)
        };
        Ok(Self {
            shared,
            plugin,
            input_scratch: vec![0.0; max_input_samples],
            output_scratch: vec![0.0; max_output_samples],
            midi_scratch: Vec::with_capacity(1024),
            parameter_scratch: Vec::with_capacity(1024),
            parameters,
            #[cfg(unix)]
            wake_socket,
            #[cfg(unix)]
            wake_path,
            reset_required: false,
            #[cfg(test)]
            classification_hook: None,
        })
    }

    /// Sleep outside the realtime host until the host publishes audio or a
    /// control request. The shared-memory state remains authoritative, so a
    /// lost/coalesced datagram only delays this wait until `timeout`.
    pub fn wait_for_notification(&self, timeout: Duration) {
        #[cfg(unix)]
        match self.wake_socket.as_ref() {
            Some(socket) => {
                let _ = socket.set_read_timeout(Some(timeout));
                let mut byte = [0_u8; 1];
                let _ = socket.recv(&mut byte);
            }
            None => std::thread::sleep(timeout),
        }
        #[cfg(not(unix))]
        std::thread::sleep(timeout);
    }

    pub fn process_one(&mut self) -> Result<ExternalPluginWorkerStep, String> {
        if let Some((sequence, request)) = self
            .shared
            .take_control_request()
            .map_err(|error| format!("failed to read external-plugin control request: {error}"))?
        {
            if self.reset_required && !matches!(request, PluginIpcControlRequest::Reset) {
                self.shared
                    .publish_control_response(
                        sequence,
                        &PluginIpcControlResponse::Error(
                            "external-plugin worker requires Reset after a process failure".into(),
                        ),
                    )
                    .map_err(|error| {
                        format!("failed to publish external-plugin control response: {error}")
                    })?;
                return Ok(ExternalPluginWorkerStep::Controlled);
            }
            let response = match request {
                PluginIpcControlRequest::Describe => {
                    self.plugin.refresh_control_thread_metadata();
                    PluginIpcControlResponse::Description {
                        parameters: self.parameters.clone(),
                        parameter_values: self
                            .parameters
                            .iter()
                            .filter_map(|parameter| {
                                self.plugin
                                    .get_parameter(&parameter.id)
                                    .map(|value| (parameter.id.clone(), value))
                            })
                            .collect(),
                        tail_length: match self.plugin.tail_length() {
                            TailLength::Finite(frames) => {
                                crate::external_plugin_ipc::PluginIpcTailLength::Finite(frames)
                            }
                            TailLength::Infinite => {
                                crate::external_plugin_ipc::PluginIpcTailLength::Infinite
                            }
                            TailLength::Unknown => {
                                crate::external_plugin_ipc::PluginIpcTailLength::Unknown
                            }
                        },
                        identity_frame_geometry: self.plugin.guarantees_identity_frame_geometry(),
                    }
                }
                PluginIpcControlRequest::Reset => match self.plugin.reset_checked() {
                    Ok(()) => {
                        self.reset_required = false;
                        self.plugin.refresh_control_thread_metadata();
                        self.shared
                            .publish_worker_tail_length(self.plugin.tail_length());
                        PluginIpcControlResponse::Ack
                    }
                    Err(error) => PluginIpcControlResponse::Error(error),
                },
                PluginIpcControlRequest::Set { id, value } => {
                    match self.plugin.set_parameter(id, value) {
                        Ok(()) => {
                            self.plugin.refresh_control_thread_metadata();
                            self.shared
                                .publish_worker_tail_length(self.plugin.tail_length());
                            PluginIpcControlResponse::Ack
                        }
                        Err(error) => PluginIpcControlResponse::Error(error),
                    }
                }
                PluginIpcControlRequest::Get { id } => {
                    PluginIpcControlResponse::Value(self.plugin.get_parameter(&id))
                }
                PluginIpcControlRequest::SaveState => self.plugin.save_opaque_state().map_or_else(
                    PluginIpcControlResponse::Error,
                    PluginIpcControlResponse::State,
                ),
                PluginIpcControlRequest::LoadState { state } => {
                    match self.plugin.load_opaque_state(&state) {
                        Ok(()) => {
                            self.plugin.refresh_control_thread_metadata();
                            self.shared
                                .publish_worker_tail_length(self.plugin.tail_length());
                            PluginIpcControlResponse::Ack
                        }
                        Err(error) => PluginIpcControlResponse::Error(error),
                    }
                }
            };
            self.shared
                .publish_control_response(sequence, &response)
                .map_err(|error| format!("failed to publish control response: {error}"))?;
            return Ok(ExternalPluginWorkerStep::Controlled);
        }
        if self.reset_required {
            return Ok(ExternalPluginWorkerStep::NoRequest);
        }

        let Some(request) = self
            .shared
            .take_worker_request()
            .map_err(|err| format!("failed to read external-plugin worker request: {err}"))?
        else {
            return Ok(ExternalPluginWorkerStep::NoRequest);
        };

        self.process_request(request)
    }

    #[must_use]
    pub fn shared(&self) -> &SecurePluginSharedMemory {
        &self.shared
    }

    fn process_request(
        &mut self,
        request: PluginIpcRequest,
    ) -> Result<ExternalPluginWorkerStep, String> {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let transport = self
                .shared
                .read_host_context(request.frames, &mut self.midi_scratch)?;
            self.shared.read_parameter_events(
                request.frames,
                &self.parameters,
                &mut self.parameter_scratch,
            )?;
            let context = ProcessContext::new(self.shared.layout().sample_rate, request.frames)
                .with_transport(transport)
                .with_all_events(&self.midi_scratch, &[], &self.parameter_scratch);
            self.shared.process_worker_request_outcome(
                self.plugin.as_mut(),
                request,
                &mut self.input_scratch,
                &mut self.output_scratch,
                &context,
            )
        }));

        #[cfg(test)]
        if matches!(&result, Ok(Ok(WorkerRequestOutcome::PluginFailed(_))))
            && let Some(hook) = self.classification_hook.take()
        {
            hook();
        }

        match result {
            Ok(Ok(WorkerRequestOutcome::Processed(frames))) => {
                Ok(ExternalPluginWorkerStep::Processed {
                    sequence: request.sequence,
                    frames,
                })
            }
            Ok(Ok(WorkerRequestOutcome::PluginFailed(_err))) => {
                self.reset_required = true;
                Ok(ExternalPluginWorkerStep::ProcessFailed {
                    sequence: request.sequence,
                })
            }
            Ok(Err(err)) => Err(format!("external-plugin worker processing failed: {err}")),
            Err(payload) => {
                self.shared.publish_worker_failure(request.sequence, 3);
                Err(format!(
                    "external-plugin worker plugin panicked: {}",
                    panic_payload_description(payload.as_ref())
                ))
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ExternalPluginWorker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.wake_path);
    }
}

fn panic_payload_description(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_plugin_host::{ExternalPluginHostBlockStatus, ExternalPluginHostProxy};
    use crate::external_plugin_ipc::{PluginIpcLayout, PluginIpcState};
    use crate::parameters::{Parameter, ParameterId, ParameterValue};
    use crate::plugin::{MidiMessage, ParameterEvent, TransportInfo};
    use crate::plugin::{PluginInfo, PluginResult, ProcessContext};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;

    struct ResumeWorkerGate(Option<mpsc::Sender<()>>);

    impl ResumeWorkerGate {
        fn release(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    impl Drop for ResumeWorkerGate {
        fn drop(&mut self) {
            self.release();
        }
    }

    struct ScalePlugin {
        channels: usize,
        factor: f32,
        latency_samples: usize,
    }

    impl Plugin for ScalePlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo::new("Scale", "0.1", "test")
        }

        fn input_channels(&self) -> usize {
            self.channels
        }

        fn output_channels(&self) -> usize {
            self.channels
        }

        fn latency_samples(&self) -> usize {
            self.latency_samples
        }

        fn parameters(&self) -> Vec<Parameter> {
            Vec::new()
        }

        fn set_parameter(&mut self, _: ParameterId, _: ParameterValue) -> PluginResult<()> {
            Ok(())
        }

        fn get_parameter(&self, _: &ParameterId) -> Option<ParameterValue> {
            None
        }

        fn process(
            &mut self,
            input: &[f32],
            output: &mut [f32],
            context: &ProcessContext,
        ) -> PluginResult<usize> {
            let samples = context.num_frames * self.channels;
            for idx in 0..samples {
                output[idx] = input[idx] * self.factor;
            }
            Ok(context.num_frames)
        }
    }

    struct PanickingPlugin {
        channels: usize,
    }

    struct RecoverableFailurePlugin {
        fail_until_reset: bool,
        fail_reset: bool,
        gain: f32,
    }

    struct ProtocolPlugin {
        value: f32,
        observed: Arc<Mutex<Option<ObservedContext>>>,
    }

    type ObservedContext = (f64, usize, usize, u64, f64);

    impl Plugin for ProtocolPlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo::new("Protocol", "0.1", "test")
        }
        fn input_channels(&self) -> usize {
            1
        }
        fn output_channels(&self) -> usize {
            1
        }
        fn parameters(&self) -> Vec<Parameter> {
            vec![Parameter::new_float("value", "Value", 1.0, 0.0, 4.0)]
        }
        fn set_parameter(&mut self, id: ParameterId, value: ParameterValue) -> PluginResult<()> {
            if id.as_str() != "value" {
                return Err("unknown parameter".into());
            }
            self.value = value
                .as_float()
                .ok_or_else(|| "expected float".to_string())?;
            Ok(())
        }
        fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
            (id.as_str() == "value").then_some(ParameterValue::Float(self.value))
        }
        fn save_opaque_state(&self) -> PluginResult<Vec<u8>> {
            Ok(self.value.to_le_bytes().to_vec())
        }
        fn load_opaque_state(&mut self, state: &[u8]) -> PluginResult<()> {
            let bytes: [u8; 4] = state.try_into().map_err(|_| "invalid state".to_string())?;
            self.value = f32::from_le_bytes(bytes);
            Ok(())
        }
        fn process(
            &mut self,
            input: &[f32],
            output: &mut [f32],
            context: &ProcessContext,
        ) -> PluginResult<usize> {
            *self.observed.lock().unwrap() = Some((
                context.sample_rate,
                context
                    .midi_events
                    .first()
                    .map_or(usize::MAX, |event| event.sample_offset),
                context
                    .parameter_events
                    .first()
                    .map_or(usize::MAX, |event| event.sample_offset),
                context.transport.sample_position,
                context.transport.bpm,
            ));
            output[..context.num_frames].copy_from_slice(&input[..context.num_frames]);
            Ok(context.num_frames)
        }
    }

    impl Plugin for PanickingPlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo::new("Panic", "0.1", "test")
        }

        fn input_channels(&self) -> usize {
            self.channels
        }

        fn output_channels(&self) -> usize {
            self.channels
        }

        fn parameters(&self) -> Vec<Parameter> {
            Vec::new()
        }

        fn set_parameter(&mut self, _: ParameterId, _: ParameterValue) -> PluginResult<()> {
            Ok(())
        }

        fn get_parameter(&self, _: &ParameterId) -> Option<ParameterValue> {
            None
        }

        fn process(&mut self, _: &[f32], _: &mut [f32], _: &ProcessContext) -> PluginResult<usize> {
            panic!("worker plugin crash")
        }
    }

    impl Plugin for RecoverableFailurePlugin {
        fn info(&self) -> PluginInfo {
            PluginInfo::new("Recoverable Failure", "0.1", "test")
        }

        fn input_channels(&self) -> usize {
            2
        }

        fn output_channels(&self) -> usize {
            2
        }

        fn parameters(&self) -> Vec<Parameter> {
            Vec::new()
        }

        fn set_parameter(&mut self, _: ParameterId, _: ParameterValue) -> PluginResult<()> {
            Ok(())
        }

        fn get_parameter(&self, _: &ParameterId) -> Option<ParameterValue> {
            None
        }

        fn reset(&mut self) {
            self.fail_until_reset = false;
        }

        fn reset_checked(&mut self) -> PluginResult<()> {
            if self.fail_reset {
                return Err("injected reset refusal".into());
            }
            self.reset();
            Ok(())
        }

        fn process(
            &mut self,
            input: &[f32],
            output: &mut [f32],
            context: &ProcessContext,
        ) -> PluginResult<usize> {
            if self.fail_until_reset {
                return Err("injected processing refusal".into());
            }
            let samples = context.num_frames * 2;
            for index in 0..samples {
                output[index] = input[index] * self.gain;
            }
            Ok(context.num_frames)
        }
    }

    #[test]
    fn test_worker_process_one_publishes_output() {
        let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
        let mut host_shared = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host_shared.path()).unwrap();
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(ScalePlugin {
                channels: 2,
                factor: 4.0,
                latency_samples: 96,
            }),
        )
        .unwrap();
        assert_eq!(host_shared.worker_latency_samples(), Some(96));

        let input = vec![0.25, -0.5, 1.0, -1.0];
        let mut output = vec![0.0; input.len()];
        host_shared.publish_host_block(9, 2, &input).unwrap();

        let step = worker.process_one().unwrap();
        assert_eq!(
            step,
            ExternalPluginWorkerStep::Processed {
                sequence: 9,
                frames: 2
            }
        );
        assert_eq!(host_shared.copy_worker_output(&mut output).unwrap(), 2);
        assert_eq!(output, vec![1.0, -2.0, 4.0, -4.0]);
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::NoRequest
        );
    }

    #[test]
    fn worker_process_failure_requires_reset_then_accepts_fresh_audio() {
        let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
        let mut host = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(RecoverableFailurePlugin {
                fail_until_reset: true,
                fail_reset: false,
                gain: 1.0,
            }),
        )
        .unwrap();

        let input = vec![0.25, -0.5, 1.0, -1.0];
        host.publish_host_block(20, 2, &input).unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::ProcessFailed { sequence: 20 }
        );
        assert_eq!(host.worker_state(), PluginIpcState::WorkerFailed);
        assert_eq!(host.worker_sequence(), 20);
        assert_eq!(host.worker_failure_status_code(), 1);

        host.publish_host_block(21, 2, &input).unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::NoRequest
        );
        assert_eq!(host.host_state(), PluginIpcState::HostReady);
        assert_eq!(
            host.worker_sequence(),
            20,
            "failed-state audio was consumed"
        );

        host.clear_block();
        host.publish_control_request(1, &PluginIpcControlRequest::Reset)
            .unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Controlled
        );
        assert!(matches!(
            host.take_control_response(1).unwrap(),
            Some(PluginIpcControlResponse::Ack)
        ));
        host.clear_block();

        host.publish_host_block(22, 2, &input).unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Processed {
                sequence: 22,
                frames: 2,
            }
        );
        let mut output = vec![0.0; input.len()];
        assert_eq!(host.copy_worker_output(&mut output).unwrap(), 2);
        assert_eq!(output, input);
    }

    #[test]
    fn published_process_failure_stays_recoverable_after_proxy_acknowledges_it() {
        let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
        let mut host = ExternalPluginHostProxy::new(layout, Duration::from_millis(10)).unwrap();
        let mut observer = SecurePluginSharedMemory::open_existing(host.shared_path()).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host.shared_path()).unwrap();
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(RecoverableFailurePlugin {
                fail_until_reset: true,
                fail_reset: false,
                gain: 2.0,
            }),
        )
        .unwrap();
        let (published_tx, published_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let mut resume_gate = ResumeWorkerGate(Some(resume_tx));
        worker.classification_hook = Some(Box::new(move || {
            let _ = published_tx.send(());
            let _ = resume_rx.recv();
        }));

        let input = vec![0.25, -0.5, 1.0, -1.0];
        let mut output = vec![0.0; input.len()];
        host.process_block(&input, &mut output, 2).unwrap();
        let worker_thread = thread::spawn(move || {
            let result = worker.process_one();
            (worker, result)
        });

        let publication_seen = published_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let published_state = observer.worker_state();
        let published_sequence = observer.worker_sequence();
        let published_status = observer.worker_failure_status_code();

        // This callback runs the real resolve_pending path while the worker is
        // paused after publication. It observes status 1, clears the shared
        // block, and latches the proxy before the worker classifies its local
        // outcome.
        let (frames, _) = host.process_block(&input, &mut output, 2).unwrap();
        resume_gate.release();
        let (mut worker, result) = worker_thread.join().expect("worker thread panicked");

        assert!(
            publication_seen,
            "worker did not reach the publication gate"
        );
        assert_eq!(published_state, PluginIpcState::WorkerFailed);
        assert_eq!(published_sequence, 1);
        assert_eq!(published_status, 1);
        assert_eq!(frames, 2);
        assert_eq!(host.worker_failure_count(), 1);
        assert_eq!(observer.worker_state(), PluginIpcState::Idle);
        assert_eq!(observer.host_state(), PluginIpcState::Idle);
        assert_eq!(
            result.unwrap(),
            ExternalPluginWorkerStep::ProcessFailed { sequence: 1 }
        );
        host.process_block(&input, &mut output, 2).unwrap();
        assert_eq!(observer.host_state(), PluginIpcState::Idle);
        assert_eq!(observer.worker_sequence(), 1);
        assert_eq!(host.worker_failure_count(), 1);

        observer
            .publish_control_request(1, &PluginIpcControlRequest::Describe)
            .unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Controlled
        );
        assert!(matches!(
            observer.take_control_response(1).unwrap(),
            Some(PluginIpcControlResponse::Error(error))
                if error == "external-plugin worker requires Reset after a process failure"
        ));
        observer.clear_block();
        observer
            .publish_control_request(2, &PluginIpcControlRequest::Reset)
            .unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Controlled
        );
        assert!(matches!(
            observer.take_control_response(2).unwrap(),
            Some(PluginIpcControlResponse::Ack)
        ));
        observer.clear_block();
        host.reset_timeline_after_drain().unwrap();

        let mut blocks = Vec::with_capacity(4);
        for block_index in 0..4 {
            blocks.push(
                (0..256)
                    .map(|sample| (block_index as f32 + 1.0) * (sample as f32 - 64.0) / 128.0)
                    .collect::<Vec<_>>(),
            );
        }
        let mut outputs = vec![vec![0.0; 256]; 5];
        for block_index in 0..4 {
            let (frames, _) = host
                .process_block_with(&blocks[block_index], &mut outputs[block_index], 128, || {
                    assert!(matches!(
                        worker.process_one().unwrap(),
                        ExternalPluginWorkerStep::Processed { frames: 128, .. }
                    ));
                })
                .unwrap();
            assert_eq!(frames, 128);
        }
        host.wait_for_pending_for_drain(Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            host.flush_timeline_for_drain(&mut outputs[4], 128).unwrap(),
            ExternalPluginHostBlockStatus::Processed
        );

        assert!(outputs[0].iter().all(|sample| *sample == 0.0));
        for block_index in 0..4 {
            let expected = blocks[block_index]
                .iter()
                .map(|sample| *sample * 2.0)
                .collect::<Vec<_>>();
            assert_eq!(outputs[block_index + 1], expected);
        }
    }

    #[test]
    fn worker_reset_refusal_keeps_failed_audio_state_latched() {
        let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
        let mut host = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(RecoverableFailurePlugin {
                fail_until_reset: true,
                fail_reset: true,
                gain: 1.0,
            }),
        )
        .unwrap();

        let input = vec![0.25, -0.5, 1.0, -1.0];
        host.publish_host_block(30, 2, &input).unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::ProcessFailed { sequence: 30 }
        );
        host.clear_block();
        host.publish_control_request(1, &PluginIpcControlRequest::Reset)
            .unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Controlled
        );
        assert!(matches!(
            host.take_control_response(1).unwrap(),
            Some(PluginIpcControlResponse::Error(error)) if error == "injected reset refusal"
        ));
        host.clear_block();
        host.publish_host_block(31, 2, &input).unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::NoRequest
        );
        assert_eq!(
            host.worker_sequence(),
            30,
            "failed reset cleared the worker latch"
        );
        assert_eq!(host.host_state(), PluginIpcState::HostReady);
    }

    #[test]
    fn test_worker_marks_failure_when_plugin_panics() {
        let layout = PluginIpcLayout::new(48_000, 128, 2, 2).unwrap();
        let mut host_shared = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host_shared.path()).unwrap();
        let mut worker =
            ExternalPluginWorker::new(worker_shared, Box::new(PanickingPlugin { channels: 2 }))
                .unwrap();

        let input = vec![0.25, -0.5, 1.0, -1.0];
        host_shared.publish_host_block(10, 2, &input).unwrap();

        let err = worker.process_one().unwrap_err();
        assert!(err.contains("panicked"));
        assert_eq!(host_shared.worker_state(), PluginIpcState::WorkerFailed);
        assert_eq!(host_shared.worker_sequence(), 10);
    }

    #[test]
    fn versioned_ipc_preserves_event_offsets_and_transport() {
        let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
        let mut host = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
        let observed = Arc::new(Mutex::new(None));
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(ProtocolPlugin {
                value: 1.0,
                observed: Arc::clone(&observed),
            }),
        )
        .unwrap();
        let midi = [crate::plugin::MidiEvent::new(
            11,
            MidiMessage::note_on(0, 60, 100),
        )];
        let automation = [ParameterEvent::new(
            23,
            ParameterId::from("value"),
            ParameterValue::Float(2.0),
        )];
        let context = ProcessContext::new(48_000, 64)
            .with_transport(TransportInfo::at_sample(12_345, 48_000).with_tempo(93.0, 48_000))
            .with_all_events(&midi, &[], &automation);
        let parameter_event = crate::external_plugin_ipc::PluginIpcParameterEvent {
            sample_offset: 23,
            parameter_index: 0,
            value_tag: 0,
            value_bits: 2.0_f32.to_bits(),
        };
        host.publish_host_block_with_events(1, 64, &[0.0; 64], &context, &[parameter_event])
            .unwrap();
        assert!(matches!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Processed { .. }
        ));
        assert_eq!(
            *observed.lock().unwrap(),
            Some((48_000.0, 11, 23, 12_345, 93.0))
        );
    }

    #[test]
    fn worker_process_context_receives_exact_fractional_ipc_rate() {
        for rate in [1_234.567_8_f64, 12_345.678] {
            let layout = PluginIpcLayout::new(rate, 64, 1, 1).unwrap();
            let mut host = SecurePluginSharedMemory::create(layout).unwrap();
            let worker_shared = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
            let observed = Arc::new(Mutex::new(None));
            let mut worker = ExternalPluginWorker::new(
                worker_shared,
                Box::new(ProtocolPlugin {
                    value: 1.0,
                    observed: Arc::clone(&observed),
                }),
            )
            .unwrap();
            host.publish_host_block(1, 16, &[0.0; 16]).unwrap();
            assert!(matches!(
                worker.process_one().unwrap(),
                ExternalPluginWorkerStep::Processed {
                    sequence: 1,
                    frames: 16
                }
            ));
            assert_eq!(
                observed.lock().unwrap().unwrap().0.to_bits(),
                rate.to_bits()
            );
        }
    }

    #[test]
    fn versioned_control_protocol_round_trips_parameters_and_state() {
        let layout = PluginIpcLayout::new(48_000, 64, 1, 1).unwrap();
        let mut host = SecurePluginSharedMemory::create(layout).unwrap();
        let worker_shared = SecurePluginSharedMemory::open_existing(host.path()).unwrap();
        let mut worker = ExternalPluginWorker::new(
            worker_shared,
            Box::new(ProtocolPlugin {
                value: 1.0,
                observed: Arc::new(Mutex::new(None)),
            }),
        )
        .unwrap();

        host.publish_control_request(1, &PluginIpcControlRequest::Describe)
            .unwrap();
        assert_eq!(
            worker.process_one().unwrap(),
            ExternalPluginWorkerStep::Controlled
        );
        match host.take_control_response(1).unwrap().unwrap() {
            PluginIpcControlResponse::Description { parameters, .. } => {
                assert_eq!(parameters[0].id.as_str(), "value");
            }
            response => panic!("unexpected response: {response:?}"),
        }

        host.publish_control_request(
            2,
            &PluginIpcControlRequest::Set {
                id: ParameterId::from("value"),
                value: ParameterValue::Float(3.0),
            },
        )
        .unwrap();
        worker.process_one().unwrap();
        assert!(matches!(
            host.take_control_response(2).unwrap(),
            Some(PluginIpcControlResponse::Ack)
        ));
        host.publish_control_request(3, &PluginIpcControlRequest::SaveState)
            .unwrap();
        worker.process_one().unwrap();
        let state = match host.take_control_response(3).unwrap().unwrap() {
            PluginIpcControlResponse::State(state) => state,
            response => panic!("unexpected response: {response:?}"),
        };
        assert_eq!(f32::from_le_bytes(state.try_into().unwrap()), 3.0);

        host.publish_control_request(
            4,
            &PluginIpcControlRequest::LoadState {
                state: 1.5_f32.to_le_bytes().to_vec(),
            },
        )
        .unwrap();
        worker.process_one().unwrap();
        assert!(matches!(
            host.take_control_response(4).unwrap(),
            Some(PluginIpcControlResponse::Ack)
        ));
        host.publish_control_request(
            5,
            &PluginIpcControlRequest::Get {
                id: ParameterId::from("value"),
            },
        )
        .unwrap();
        worker.process_one().unwrap();
        assert!(matches!(
            host.take_control_response(5).unwrap(),
            Some(PluginIpcControlResponse::Value(Some(ParameterValue::Float(value)))) if value == 1.5
        ));
    }
}

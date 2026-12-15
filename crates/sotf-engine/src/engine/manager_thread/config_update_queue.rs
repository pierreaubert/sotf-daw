use super::super::{
    AudioEngineState, ConfigEvent, ConfigWatcher, DecoderCommand, DecoderThread, EngineConfig,
    GcThread, HostUpdateTicket, PlaybackCommand, PlaybackConfiguration, PlaybackReconfigureRequest,
    PlaybackStopAck, PlaybackStopRequest, PlaybackThread, PluginDataCache, ProcessingCommand,
    ProcessingThread, ThreadEvent, plan_engine_features,
};
use super::apply::{
    AsyncHostBuildMessage, prepare_host_callback_capacity, spawn_host_build_worker,
    store_plugin_build_diagnostics,
};
use super::config_error::{ensure_output_channel_capacity, load_config_file};
#[cfg(test)]
use super::config_update_metrics::ConfigUpdateMetrics;
use super::consts::{MAX_THREAD_EVENTS_PER_TICK, PLUGIN_INIT_TIMEOUT_MS, SPIN_MS_CHECK_MANAGER};
use super::misc::initial_engine_state_from_config;
#[cfg(feature = "streaming")]
use super::misc::start_network_stream_server;
use super::types::ConfigUpdatePriority;
use super::validate::validate_gapless_source_compatible;
use super::{ManagerReply, ManagerRequest};
use crate::engine::fsm::{ManagerEffect, ManagerInput, ManagerKernel, ManagerStaticConfig};
use crate::engine::kernel::EngineClock;
use crate::engine::processing_thread::{
    build_plugin_graph_host_with_policy, build_plugin_host_with_policy,
};
use crate::engine::worker_death::worker_death_disposition;
use crate::{DsdOutputStatus, OutputAccessStatus};
use arc_swap::ArcSwap;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, sync_channel};
use std::time::Duration;

#[cfg(test)]
fn drain_thread_events(
    event_rx: &super::super::EventReceiver,
    state: &Arc<ArcSwap<AudioEngineState>>,
) -> usize {
    let lifecycle_iter = event_rx.lifecycle().try_iter();
    let telemetry_iter = event_rx
        .telemetry()
        .try_iter()
        .take(MAX_THREAD_EVENTS_PER_TICK);
    super::thread_event_visitor::update_state_with_events(
        lifecycle_iter.chain(telemetry_iter),
        state,
    )
}

/// Legacy config update queue wrapper retained for `apply.rs` synchronous unit tests.
#[cfg(test)]
pub(in crate::engine::manager_thread) struct ConfigUpdateQueue {
    pub(in crate::engine::manager_thread) metrics: ConfigUpdateMetrics,
    pub(super) max_block_frames: Option<usize>,
}

#[cfg(test)]
impl ConfigUpdateQueue {
    pub(in crate::engine::manager_thread) fn new() -> Self {
        Self {
            metrics: ConfigUpdateMetrics::new(),
            max_block_frames: None,
        }
    }
}

fn sync_initial_playback_volume(processing: &ProcessingThread, volume: f32) -> Result<(), String> {
    let request_id = processing.send_command(ProcessingCommand::SetPlaybackVolume(volume))?;
    super::wait::wait_for_processing_ack(
        processing,
        request_id,
        Duration::from_millis(super::consts::PROCESSING_COMMAND_TIMEOUT_MS),
    )
}

fn collect_event_burst(
    first_lifecycle: Option<ThreadEvent>,
    first_telemetry: Option<ThreadEvent>,
    event_rx: &super::super::EventReceiver,
) -> Vec<ThreadEvent> {
    let mut batch = Vec::new();
    if let Some(ev) = first_lifecycle {
        batch.push(ev);
    }
    batch.extend(event_rx.lifecycle().try_iter());
    let mut telemetry_budget = MAX_THREAD_EVENTS_PER_TICK;
    if let Some(ev) = first_telemetry {
        batch.push(ev);
        telemetry_budget = telemetry_budget.saturating_sub(1);
    }
    batch.extend(event_rx.telemetry().try_iter().take(telemetry_budget));
    batch
}

fn translate_watcher_event(event: ConfigEvent, config: &EngineConfig) -> ManagerInput {
    match event {
        ConfigEvent::ConfigChanged(_) | ConfigEvent::Reload => {
            let priority = match event {
                ConfigEvent::Reload => ConfigUpdatePriority::SignalReload,
                _ => ConfigUpdatePriority::FileWatcher,
            };
            let Some(config_path) = config.config_path.as_ref() else {
                return ManagerInput::Tick;
            };
            let retry_torn_write = matches!(&event, ConfigEvent::ConfigChanged(_));
            let mut load_result = load_config_file(config_path);
            for _ in 1..3 {
                if load_result.is_ok() || !retry_torn_write {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                load_result = load_config_file(config_path);
            }
            ManagerInput::WatcherConfigLoaded {
                priority,
                result: load_result.map(|c| c.plugins).map_err(|e| e.to_string()),
            }
        }
        ConfigEvent::Shutdown => ManagerInput::WatcherShutdownSignal,
    }
}

/// Imperative shell binding [`ManagerKernel`] to worker channels without mid-command blocking.
struct ManagerShell<'a> {
    config: &'a EngineConfig,
    clock: &'a EngineClock,
    decoder: &'a mut DecoderThread,
    processing: &'a mut ProcessingThread,
    playback: &'a mut PlaybackThread,
    response_tx: &'a Sender<ManagerReply>,
    state: &'a Arc<ArcSwap<AudioEngineState>>,
    stop_ack_tx: &'a crossbeam::channel::Sender<(u64, PlaybackStopAck)>,
    reconf_tx: &'a crossbeam::channel::Sender<(u64, Result<PlaybackConfiguration, String>)>,
    host_build_tx: &'a crossbeam::channel::Sender<AsyncHostBuildMessage>,

    decoder_op_by_req: HashMap<u64, u64>,
    decoder_req_by_op: HashMap<u64, u64>,
    processing_op_by_req: HashMap<u64, u64>,
    processing_req_by_op: HashMap<u64, u64>,
    host_tickets_by_op: HashMap<u64, (u64, HostUpdateTicket)>,
    reconf_tickets_by_id: HashMap<u64, HostUpdateTicket>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveOutcome {
    Continue,
    Shutdown { reply_id: Option<u64> },
}

impl ManagerShell<'_> {
    /// Pump `initial_input` and any synchronous non-blocking follow-up outcomes through
    /// `kernel`, publishing at most one `AudioEngineState` snapshot if state mutated.
    fn drive(&mut self, kernel: &mut ManagerKernel, initial_input: ManagerInput) -> DriveOutcome {
        let mut queue = VecDeque::with_capacity(4);
        queue.push_back(initial_input);
        let mut outcome = DriveOutcome::Continue;

        while let Some(input) = queue.pop_front() {
            let effects = kernel.step(input, self.clock.now());
            for effect in effects {
                self.execute_effect(effect, &mut queue, &mut outcome);
            }
        }

        if kernel.take_state_dirty() {
            self.state.store(Arc::new(kernel.project_engine_state()));
        }

        outcome
    }

    fn execute_effect(
        &mut self,
        effect: ManagerEffect,
        follow_ups: &mut VecDeque<ManagerInput>,
        outcome: &mut DriveOutcome,
    ) {
        match effect {
            ManagerEffect::Reply { id, response } => {
                if let Err(e) = self.response_tx.send(ManagerReply { id, response }) {
                    log::trace!("[Manager Thread] Response receiver dropped: {e}");
                }
            }
            ManagerEffect::DispatchDecoder {
                op_id,
                command,
                counted_flush,
                prepare_pause_flush,
            } => {
                debug_assert_eq!(counted_flush, crate::engine::emits_stream_flush(&command));
                if prepare_pause_flush
                    && let Err(e) = self
                        .playback
                        .send_command(PlaybackCommand::PrepareStreamFlush)
                {
                    follow_ups.push_back(ManagerInput::DispatchOutcome {
                        op_id,
                        result: Err(e),
                    });
                    return;
                }
                match self.decoder.send_command(command) {
                    Ok(req_id) => {
                        self.decoder_op_by_req.insert(req_id, op_id);
                        self.decoder_req_by_op.insert(op_id, req_id);
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Ok(()),
                        });
                    }
                    Err(e) => {
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Err(e),
                        });
                    }
                }
            }
            ManagerEffect::ValidateAndDispatchQueueNext { op_id, source } => {
                if let Err(e) = validate_gapless_source_compatible(
                    &source,
                    self.config.input_channels,
                    self.config.dsd_output,
                ) {
                    follow_ups.push_back(ManagerInput::DispatchOutcome {
                        op_id,
                        result: Err(e),
                    });
                    return;
                }
                match self.decoder.send_command(DecoderCommand::QueueNext(source)) {
                    Ok(req_id) => {
                        self.decoder_op_by_req.insert(req_id, op_id);
                        self.decoder_req_by_op.insert(op_id, req_id);
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Ok(()),
                        });
                    }
                    Err(e) => {
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Err(e),
                        });
                    }
                }
            }
            ManagerEffect::SendDecoderBestEffort(cmd) => {
                let _ = self.decoder.send_command(cmd);
            }
            ManagerEffect::AbandonDecoderOp { op_id } => {
                if let Some(req_id) = self.decoder_req_by_op.remove(&op_id) {
                    self.decoder_op_by_req.remove(&req_id);
                    self.decoder.abandon_request(req_id);
                }
            }
            ManagerEffect::CancelDecodeAttempt(attempt) => {
                self.decoder.cancel_decode_attempt(attempt);
            }
            ManagerEffect::DispatchProcessing { op_id, command } => {
                let expects_reply = matches!(
                    command,
                    ProcessingCommand::CommitHostUpdate(_)
                        | ProcessingCommand::SetPlaybackVolume(_)
                        | ProcessingCommand::SetParameter { .. }
                        | ProcessingCommand::Bypass(_)
                        | ProcessingCommand::GetPluginData(_)
                );
                match self.processing.send_command(command) {
                    Ok(req_id) => {
                        if expects_reply {
                            self.processing_op_by_req.insert(req_id, op_id);
                            self.processing_req_by_op.insert(op_id, req_id);
                        }
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Ok(()),
                        });
                    }
                    Err(e) => {
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Err(e),
                        });
                    }
                }
            }
            ManagerEffect::SendProcessingBestEffort(cmd) => {
                let _ = self.processing.send_command(cmd);
            }
            ManagerEffect::DispatchHostCommit { op_id, update } => {
                match self.processing.send_host_update(*update) {
                    Ok((generation, req_id, ticket)) => {
                        self.processing_op_by_req.insert(req_id, op_id);
                        self.processing_req_by_op.insert(op_id, req_id);
                        self.host_tickets_by_op.insert(op_id, (req_id, ticket));
                        follow_ups.push_back(ManagerInput::HostCommitDispatched {
                            op_id,
                            result: Ok(generation),
                        });
                    }
                    Err(e) => {
                        follow_ups.push_back(ManagerInput::HostCommitDispatched {
                            op_id,
                            result: Err(e),
                        });
                    }
                }
            }
            ManagerEffect::DispatchSimulatedHostCommit { .. } => {
                unreachable!("simulated host commits are only emitted in EngineSim/unit tests");
            }
            ManagerEffect::TryCancelProcessingOp { op_id } => {
                let cancelled = self
                    .processing_req_by_op
                    .get(&op_id)
                    .copied()
                    .is_none_or(|req_id| self.processing.cancel_request(req_id));
                if cancelled && let Some(req_id) = self.processing_req_by_op.remove(&op_id) {
                    self.processing_op_by_req.remove(&req_id);
                    self.processing.abandon_request(req_id);
                }
                follow_ups.push_back(ManagerInput::CancelOutcome { op_id, cancelled });
            }
            ManagerEffect::CancelAndAbandonProcessingOp { op_id } => {
                if let Some(req_id) = self.processing_req_by_op.remove(&op_id) {
                    self.processing_op_by_req.remove(&req_id);
                    self.processing.cancel_request(req_id);
                    self.processing.abandon_request(req_id);
                }
            }
            ManagerEffect::TryCancelHostCommit {
                op_id,
                generation: _,
            } => {
                let cancelled = self
                    .host_tickets_by_op
                    .get(&op_id)
                    .is_none_or(|(_, ticket)| ticket.cancel());
                if cancelled && let Some((req_id, _)) = self.host_tickets_by_op.remove(&op_id) {
                    self.processing_op_by_req.remove(&req_id);
                    self.processing_req_by_op.remove(&op_id);
                    self.processing.abandon_request(req_id);
                }
                follow_ups.push_back(ManagerInput::CancelOutcome { op_id, cancelled });
            }
            ManagerEffect::InvalidateHostUpdate { generation } => {
                self.processing.invalidate_host_update(generation);
            }
            ManagerEffect::QuarantineProcessing {
                abandon_op_id,
                invalidate_generation,
            } => {
                self.processing.quarantine();
                if let Some(generation) = invalidate_generation {
                    self.processing.invalidate_host_update(generation);
                }
                self.host_tickets_by_op.remove(&abandon_op_id);
                if let Some(req_id) = self.processing_req_by_op.remove(&abandon_op_id) {
                    self.processing_op_by_req.remove(&req_id);
                    self.processing.abandon_request(req_id);
                }
            }
            ManagerEffect::DispatchPlayback { op_id, command } => {
                let result = self.playback.send_command(command);
                follow_ups.push_back(ManagerInput::DispatchOutcome { op_id, result });
            }
            ManagerEffect::SendPlaybackBestEffort(command) => {
                let _ = self.playback.send_command(command);
            }
            ManagerEffect::DispatchPlaybackStop { stop_id } => {
                let request = PlaybackStopRequest::tagged(stop_id, self.stop_ack_tx.clone());
                let result = self.playback.send_command(PlaybackCommand::Stop(request));
                follow_ups.push_back(ManagerInput::DispatchOutcome {
                    op_id: stop_id,
                    result,
                });
            }
            ManagerEffect::DispatchPlaybackReconfigure {
                reconf_id,
                sample_rate,
                channels,
            } => {
                let ticket = HostUpdateTicket::new();
                let request = PlaybackReconfigureRequest::tagged(
                    reconf_id,
                    PlaybackConfiguration {
                        sample_rate,
                        channels,
                        output_generation: 0,
                    },
                    ticket.clone(),
                    self.reconf_tx.clone(),
                );
                match self
                    .playback
                    .send_command(PlaybackCommand::Reconfigure(request))
                {
                    Ok(()) => {
                        self.reconf_tickets_by_id.insert(reconf_id, ticket);
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id: reconf_id,
                            result: Ok(()),
                        });
                    }
                    Err(e) => {
                        follow_ups.push_back(ManagerInput::DispatchOutcome {
                            op_id: reconf_id,
                            result: Err(e),
                        });
                    }
                }
            }
            ManagerEffect::TryCancelPlaybackReconfigure { reconf_id } => {
                let cancelled = self
                    .reconf_tickets_by_id
                    .get(&reconf_id)
                    .is_none_or(HostUpdateTicket::cancel);
                if cancelled {
                    self.reconf_tickets_by_id.remove(&reconf_id);
                }
                follow_ups.push_back(ManagerInput::CancelOutcome {
                    op_id: reconf_id,
                    cancelled,
                });
            }
            ManagerEffect::SpawnHostBuild {
                build_id,
                spec,
                sample_rate,
                input_channels,
                oversampling_policy,
                max_block_frames,
            } => {
                spawn_host_build_worker(
                    build_id,
                    spec,
                    sample_rate,
                    input_channels,
                    oversampling_policy,
                    max_block_frames,
                    self.host_build_tx.clone(),
                );
            }
            ManagerEffect::LoadConfigFile { op_id } => {
                let result = match self.config.config_path.as_ref() {
                    Some(path) => load_config_file(path)
                        .map(|cfg| cfg.plugins)
                        .map_err(|e| e.to_string()),
                    None => Err("No config path configured".to_string()),
                };
                follow_ups.push_back(ManagerInput::ConfigFileLoaded { op_id, result });
            }
            ManagerEffect::ShutdownWorkers { reply_id } => {
                *outcome = DriveOutcome::Shutdown { reply_id };
            }
        }
    }

    fn map_decoder_response(&mut self, raw: super::super::DecoderResponse) -> Option<ManagerInput> {
        let (req_id, response) = self.decoder.accept_raw_response(raw)?;
        let op_id = self.decoder_op_by_req.remove(&req_id)?;
        self.decoder_req_by_op.remove(&op_id);
        Some(ManagerInput::DecoderReply { op_id, response })
    }

    fn map_processing_reply(
        &mut self,
        raw: crate::engine::processing_thread::ProcessingReply,
    ) -> Option<ManagerInput> {
        let (req_id, response) = self.processing.accept_raw_reply(raw)?;
        let op_id = self.processing_op_by_req.remove(&req_id)?;
        self.processing_req_by_op.remove(&op_id);
        self.host_tickets_by_op.remove(&op_id);
        Some(ManagerInput::ProcessingReply { op_id, response })
    }
}

/// Main manager thread function
pub(super) fn run_manager_thread(
    config: EngineConfig,
    command_rx: crossbeam::channel::Receiver<ManagerRequest>,
    response_tx: Sender<ManagerReply>,
    state: Arc<ArcSwap<AudioEngineState>>,
    plugin_data_cache: PluginDataCache,
    startup_tx: &mut Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
) -> Result<(), String> {
    log::debug!("[Manager Thread] Starting with config: {config:?}");
    state.store(Arc::new(initial_engine_state_from_config(&config)));

    let feature_plan = plan_engine_features(&config);
    let output_access_plan = &feature_plan.output_access;
    if config.output_access.requires_exclusive()
        && output_access_plan.status == OutputAccessStatus::Unsupported
    {
        return Err(output_access_plan.reason.clone().unwrap_or_else(|| {
            "Exclusive output is required, but no exclusive backend is available".to_string()
        }));
    }
    let dsd_output_plan = &feature_plan.dsd_output;
    if config.dsd_output.requires_bitstream_output()
        && matches!(
            dsd_output_plan.status,
            DsdOutputStatus::DopUnavailable | DsdOutputStatus::NativeUnavailable
        )
    {
        return Err(dsd_output_plan.reason.clone().unwrap_or_else(|| {
            "DSD bitstream output is required, but no DSD bitstream backend is available"
                .to_string()
        }));
    }

    // Create bounded queues for backpressure
    let queue_capacity = config.queue_capacity_frames();
    log::debug!("[Manager Thread] Queue capacity: {queue_capacity} frames");

    let (decoder_tx, decoder_rx) = crossbeam::channel::bounded(queue_capacity);
    let (processing_tx, processing_rx) = crossbeam::channel::bounded(queue_capacity);
    let (event_tx, event_rx) = super::super::event_channel(256);

    let (recycle_tx, recycle_rx) = sync_channel(queue_capacity * 2);
    let (decoder_recycle_tx, decoder_recycle_rx) = sync_channel(queue_capacity * 2);

    // Create GC thread for off-audio-thread deallocation
    let mut gc_thread = GcThread::new()?;
    let gc_tx = gc_thread.sender();

    #[cfg(feature = "streaming")]
    let mut network_stream_server = start_network_stream_server(&config, &state);
    #[cfg(feature = "streaming")]
    let network_stream_tap = network_stream_server
        .as_ref()
        .map(|(_, handle)| handle.clone());

    // Create threads
    let mut decoder_thread = DecoderThread::new(
        decoder_tx,
        event_tx.clone(),
        config.output_sample_rate,
        config.frame_size,
        decoder_recycle_rx,
        config.dsd_output,
    )?;

    let mut processing_thread = ProcessingThread::new(
        decoder_rx,
        processing_tx,
        event_tx.clone(),
        config.output_sample_rate,
        config.input_channels,
        plugin_data_cache,
        gc_tx,
        recycle_rx,
        decoder_recycle_tx.clone(),
        #[cfg(feature = "streaming")]
        network_stream_tap,
    )?;

    // Pre-fill recycle queues to avoid initial allocations in the hot path.
    let prefill_samples = config.frame_size * 64;
    for _ in 0..queue_capacity * 4 {
        let _ = recycle_tx.try_send(vec![0.0; prefill_samples]);
        let _ = decoder_recycle_tx.try_send(vec![0.0; prefill_samples]);
    }

    // Determine actual output channel count by loading plugin chain first
    let mut actual_output_sample_rate = config.output_sample_rate;
    let mut actual_output_channels = if config.initial_graph.is_some() || !config.plugins.is_empty()
    {
        log::info!(
            "[Manager Thread] Loading initial plugin chain ({} plugins)...",
            config.plugins.len()
        );

        let host_result = if let Some(graph) = &config.initial_graph {
            build_plugin_graph_host_with_policy(
                graph,
                config.output_sample_rate,
                config.input_channels,
                config.oversampling_policy,
            )
        } else {
            build_plugin_host_with_policy(
                &config.plugins,
                config.output_sample_rate,
                config.input_channels,
                config.oversampling_policy,
            )
        };

        let host_result = host_result.and_then(|result| {
            prepare_host_callback_capacity(result, Some(config.frame_size))
        });
        match host_result {
            Ok((host, build_diagnostics)) => {
                for diagnostic in &build_diagnostics {
                    log::warn!("[Manager Thread] Initial plugin load: {diagnostic}");
                }
                store_plugin_build_diagnostics(&state, build_diagnostics);
                ensure_output_channel_capacity(
                    host.output_channels(),
                    config.output_channels,
                    config.output_device.as_deref(),
                );
                let prepared = super::super::PreparedHostUpdate::prepare(
                    host,
                    config.output_sample_rate,
                    config.input_channels,
                    0,
                )?;
                let (generation, request_id, ticket) =
                    match processing_thread.send_host_update(prepared) {
                        Ok(ticket) => ticket,
                        Err(e) => {
                            return Err(format!("Failed to send initial plugin host: {e}"));
                        }
                    };

                match super::wait::wait_for_plugin_chain_update(
                    &processing_thread,
                    request_id,
                    generation,
                    &ticket,
                    Duration::from_millis(PLUGIN_INIT_TIMEOUT_MS),
                ) {
                    Ok((ch, output_sample_rate, latency_samples)) => {
                        actual_output_sample_rate = output_sample_rate;
                        log::info!(
                            "[Manager Thread] Initial plugin chain loaded, output channels: {ch}, latency: {latency_samples} samples"
                        );
                        {
                            let mut new_state = (**state.load()).clone();
                            new_state.num_channels = ch;
                            new_state.sample_rate = output_sample_rate;
                            new_state.plugin_latency_samples = latency_samples;
                            state.store(Arc::new(new_state));
                        }
                        ch
                    }
                    Err(error) => {
                        return Err(format!("Plugin chain initialization failed: {error}"));
                    }
                }
            }
            Err(diagnostic) => {
                store_plugin_build_diagnostics(&state, vec![diagnostic.clone()]);
                return Err(format!(
                    "Failed to build initial plugin chain: {diagnostic}"
                ));
            }
        }
    } else {
        config.output_channels
    };

    if actual_output_channels > config.output_channels && config.output_channels > 0 {
        log::info!(
            "[Manager Thread] Clamping playback from {} to {} channels (config limit)",
            actual_output_channels,
            config.output_channels
        );
        actual_output_channels = config.output_channels;
    }

    {
        let mut new_state = (**state.load()).clone();
        new_state.playback_channels = actual_output_channels;
        state.store(Arc::new(new_state));
    }

    log::info!(
        "[Manager Thread] CREATING playback thread with {actual_output_channels} channels"
    );

    let mut playback_thread = PlaybackThread::new_with_sink(
        processing_rx,
        event_tx.clone(),
        actual_output_sample_rate,
        config.buffer_ms,
        actual_output_channels,
        config.frame_size,
        config.output_device.clone(),
        recycle_tx,
        config.allow_virtual_output,
        config.output_access,
        config.sink_type.clone(),
    )?;

    #[cfg(feature = "test-util")]
    {
        let mut observed = (**state.load()).clone();
        observed.lab_pcm_probe = playback_thread.lab_pcm_probe();
        state.store(Arc::new(observed));
    }

    // Set initial volume and mute
    sync_initial_playback_volume(&processing_thread, config.volume)?;
    playback_thread.send_command(PlaybackCommand::SetVolume(config.volume))?;
    playback_thread.send_command(PlaybackCommand::Mute(config.muted))?;

    // Start silent/capture source mode for driver playback
    if config.driver_mode {
        log::info!("[Manager Thread] Starting silent source mode for driver input");
        let command = match config.capture_source.clone() {
            Some(source) => {
                DecoderCommand::StartCaptureSource(source, config.input_channels.max(1))
            }
            None => DecoderCommand::StartSilentSource(config.input_channels.max(1)),
        };
        decoder_thread.send_command(command)?;
    }

    let config_watcher = if config_watcher_enabled(&config) {
        match ConfigWatcher::new(config.config_path.clone(), config.watch_signals) {
            Ok(watcher) => {
                log::debug!("[Manager Thread] Config watcher enabled");
                Some(watcher)
            }
            Err(e) => {
                log::debug!("[Manager Thread] Failed to create config watcher: {e}");
                None
            }
        }
    } else {
        None
    };

    // Instantiate the authoritative Sans-I/O ManagerKernel from the initialized engine state.
    let clock_origin = std::time::Instant::now();
    let clock = EngineClock::with_origin(clock_origin);
    let mut static_cfg = ManagerStaticConfig::from_engine_config(&config);
    static_cfg.clock_origin = Some(clock_origin);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        static_cfg.external_worker_maintenance = true;
    }
    let mut kernel =
        ManagerKernel::from_initial_state((**state.load()).clone(), static_cfg, clock.now());

    // Selectable reply & async-work channels (Option A non-blocking select! loop).
    let mut decoder_reply_rx = decoder_thread.reply_receiver();
    let mut decoder_async_err_rx = decoder_thread.async_error_receiver().clone();
    let mut processing_reply_rx = processing_thread.reply_receiver();
    let (stop_ack_tx, stop_ack_rx) = crossbeam::channel::unbounded::<(u64, PlaybackStopAck)>();
    let (reconf_tx, reconf_rx) =
        crossbeam::channel::unbounded::<(u64, Result<PlaybackConfiguration, String>)>();
    let (host_build_tx, host_build_rx) = crossbeam::channel::unbounded::<AsyncHostBuildMessage>();

    log::debug!("[Manager Thread] All threads started");
    if let Some(tx) = startup_tx.take() {
        let _ = tx.send(Ok(()));
    }

    let mut decoder_exit_reported = false;
    let mut processing_exit_reported = false;
    let mut playback_exit_reported = false;
    let mut shutdown_reply_id: Option<u64> = None;

    {
        let mut shell = ManagerShell {
            config: &config,
            clock: &clock,
            decoder: &mut decoder_thread,
            processing: &mut processing_thread,
            playback: &mut playback_thread,
            response_tx: &response_tx,
            state: &state,
            stop_ack_tx: &stop_ack_tx,
            reconf_tx: &reconf_tx,
            host_build_tx: &host_build_tx,
            decoder_op_by_req: HashMap::new(),
            decoder_req_by_op: HashMap::new(),
            processing_op_by_req: HashMap::new(),
            processing_req_by_op: HashMap::new(),
            host_tickets_by_op: HashMap::new(),
            reconf_tickets_by_id: HashMap::new(),
        };

        loop {
            // 1. Poll worker quarantine and durable exit slots before event draining.
            if let DriveOutcome::Shutdown { reply_id } = shell.drive(
                &mut kernel,
                ManagerInput::WorkerHealthSnapshot {
                    decoder_finished: shell.decoder.is_finished(),
                    processing_finished: shell.processing.is_finished(),
                    processing_quarantined: shell.processing.is_quarantined(),
                    playback_finished: shell.playback.is_finished(),
                },
            ) {
                shutdown_reply_id = reply_id;
                break;
            }

            for (worker, slot, finished, reported) in [
                (
                    "decoder",
                    shell.decoder.exit_status(),
                    shell.decoder.is_finished(),
                    &mut decoder_exit_reported,
                ),
                (
                    "processing",
                    shell.processing.exit_status(),
                    shell.processing.is_finished(),
                    &mut processing_exit_reported,
                ),
                (
                    "playback",
                    shell.playback.exit_status(),
                    shell.playback.is_finished(),
                    &mut playback_exit_reported,
                ),
            ] {
                if !*reported && let Some(death) = worker_death_disposition(slot, finished) {
                    *reported = true;
                    let retained_peak = Some(f32::from_bits(
                        shell
                            .playback
                            .retained_output_peak_bits()
                            .load(Ordering::Acquire),
                    ));
                    log::error!("[Manager Thread] worker dead ({worker}): {}", death.label());
                    shell.drive(
                        &mut kernel,
                        ManagerInput::WorkerDied {
                            worker,
                            kind: death,
                            retained_peak,
                        },
                    );
                }
            }

            // 2. Drain bounded event bursts and reliable async decoder errors.
            let events = collect_event_burst(None, None, &event_rx);
            if !events.is_empty() {
                shell.drive(&mut kernel, ManagerInput::ThreadEventBatch(events));
            }

            let async_errors = shell.decoder.drain_async_errors();
            if !async_errors.is_empty() {
                shell.drive(&mut kernel, ManagerInput::DecoderAsyncErrors(async_errors));
            }

            // 3. Drain config watcher events (non-blocking).
            if let Some(ref watcher) = config_watcher
                && let Some(config_event) = watcher.try_recv()
            {
                let input = translate_watcher_event(config_event, &config);
                if let DriveOutcome::Shutdown { reply_id } = shell.drive(&mut kernel, input) {
                    shutdown_reply_id = reply_id;
                    break;
                }
            }

            // 4. Advance deadlines and start queued background work if idle.
            if let DriveOutcome::Shutdown { reply_id } = shell.drive(&mut kernel, ManagerInput::Tick)
            {
                shutdown_reply_id = reply_id;
                break;
            }

            let spin_budget = Duration::from_millis(SPIN_MS_CHECK_MANAGER);
            let wait_timeout = match kernel.next_deadline() {
                Some(deadline) => clock.remaining_until(deadline).min(spin_budget),
                None => spin_budget,
            };

            // 5. Reactive non-blocking wait over all command, event, and worker reply channels.
            crossbeam::channel::select! {
                recv(command_rx) -> result => {
                    if let Ok(request) = result {
                        if let DriveOutcome::Shutdown { reply_id } = shell.drive(
                            &mut kernel,
                            ManagerInput::Command {
                                id: request.id,
                                command: request.command,
                            },
                        ) {
                            shutdown_reply_id = reply_id;
                            break;
                        }
                    } else {
                        log::debug!("[Manager Thread] Command channel disconnected");
                        let _ = shell.drive(&mut kernel, ManagerInput::CommandChannelDisconnected);
                        break;
                    }
                }
                recv(event_rx.lifecycle()) -> result => {
                    if let Ok(event) = result {
                        let batch = collect_event_burst(Some(event), None, &event_rx);
                        shell.drive(&mut kernel, ManagerInput::ThreadEventBatch(batch));
                    }
                }
                recv(event_rx.telemetry()) -> result => {
                    if let Ok(event) = result {
                        let batch = collect_event_burst(None, Some(event), &event_rx);
                        shell.drive(&mut kernel, ManagerInput::ThreadEventBatch(batch));
                    }
                }
                recv(decoder_reply_rx) -> result => {
                    if let Ok(raw_resp) = result {
                        // Drain any causally preceding async decoder error before processing the reply
                        // so sync failures (`PlayAt`, `Seek("No decoder")`) chain root causes faithfully.
                        let async_errors = shell.decoder.drain_async_errors();
                        if !async_errors.is_empty() {
                            shell.drive(&mut kernel, ManagerInput::DecoderAsyncErrors(async_errors));
                        }
                        if let Some(input) = shell.map_decoder_response(raw_resp) {
                            shell.drive(&mut kernel, input);
                        }
                    } else {
                        decoder_reply_rx = crossbeam::channel::never();
                        shell.drive(&mut kernel, ManagerInput::DecoderReplyDisconnected);
                    }
                }
                recv(decoder_async_err_rx) -> result => {
                    if let Ok(first_err) = result {
                        let mut errs = vec![first_err];
                        errs.extend(shell.decoder.drain_async_errors());
                        shell.drive(&mut kernel, ManagerInput::DecoderAsyncErrors(errs));
                    } else {
                        decoder_async_err_rx = crossbeam::channel::never();
                    }
                }
                recv(processing_reply_rx) -> result => {
                    if let Ok(raw_reply) = result {
                        if let Some(input) = shell.map_processing_reply(raw_reply) {
                            shell.drive(&mut kernel, input);
                        }
                    } else {
                        processing_reply_rx = crossbeam::channel::never();
                        shell.drive(&mut kernel, ManagerInput::ProcessingReplyDisconnected);
                    }
                }
                recv(stop_ack_rx) -> result => {
                    if let Ok((stop_id, ack)) = result {
                        shell.drive(&mut kernel, ManagerInput::PlaybackStopAck { stop_id, ack });
                    }
                }
                recv(reconf_rx) -> result => {
                    if let Ok((reconf_id, reconf_result)) = result {
                        shell.reconf_tickets_by_id.remove(&reconf_id);
                        shell.drive(
                            &mut kernel,
                            ManagerInput::PlaybackReconfigureReply {
                                reconf_id,
                                result: reconf_result,
                            },
                        );
                    }
                }
                recv(host_build_rx) -> result => {
                    if let Ok((build_id, build_result)) = result {
                        shell.drive(
                            &mut kernel,
                            ManagerInput::HostBuildCompleted {
                                build_id,
                                result: build_result,
                            },
                        );
                    }
                }
                default(wait_timeout) => {
                    // Periodic housekeeping / exact deadline wakeup.
                }
            }
        }
    }

    // Cleanup
    log::debug!("[Manager Thread] Shutting down threads");
    log::info!(
        "[Manager Thread] Config Update Metrics: {} total, {} success ({:.1}%), {} failed, {} rejected, avg {:.0}ms, max queue depth: {}",
        kernel.config_queue.metrics.total_updates,
        kernel.config_queue.metrics.successful_updates,
        kernel.config_queue.metrics.success_rate() * 100.0,
        kernel.config_queue.metrics.failed_updates,
        kernel.config_queue.metrics.rejected_updates,
        kernel.config_queue.metrics.avg_update_time_ms(),
        kernel.config_queue.metrics.max_queue_depth
    );

    decoder_thread.shutdown();
    processing_thread.shutdown();
    playback_thread.shutdown();
    #[cfg(feature = "streaming")]
    if let Some((server, _)) = network_stream_server.as_mut() {
        server.shutdown();
    }
    gc_thread.shutdown();

    let _ = kernel.step(ManagerInput::ShutdownComplete, clock.now());

    if let Some(id) = shutdown_reply_id {
        let _ = response_tx.send(ManagerReply {
            id,
            response: super::super::ManagerResponse::Shutdown,
        });
    }

    log::debug!("[Manager Thread] Stopped");
    Ok(())
}

fn config_watcher_enabled(config: &super::super::EngineConfig) -> bool {
    config.watch_config || config.watch_signals
}

#[cfg(test)]
mod event_drain_tests {
    use super::super::super::ThreadEvent;
    use super::*;

    #[test]
    fn event_bursts_are_drained_in_bounded_batches() {
        let state = Arc::new(ArcSwap::from_pointee(AudioEngineState {
            seeking: true,
            ..AudioEngineState::default()
        }));
        let (event_tx, event_rx) =
            super::super::super::event_channel(MAX_THREAD_EVENTS_PER_TICK + 16);

        for position in 0..(MAX_THREAD_EVENTS_PER_TICK + 10) {
            event_tx
                .try_send(ThreadEvent::PositionUpdate(position as f64))
                .unwrap();
        }
        event_tx.try_send(ThreadEvent::SeekComplete).unwrap();

        assert_eq!(
            drain_thread_events(&event_rx, &state),
            MAX_THREAD_EVENTS_PER_TICK + 1
        );
        assert!(!state.load().seeking);
        assert_eq!(drain_thread_events(&event_rx, &state), 10);
        assert_eq!(drain_thread_events(&event_rx, &state), 0);
    }

    #[test]
    fn signal_only_configuration_starts_the_watcher() {
        let signal_only = super::super::super::EngineConfig {
            watch_signals: true,
            watch_config: false,
            ..super::super::super::EngineConfig::default()
        };
        let file_only = super::super::super::EngineConfig {
            watch_signals: false,
            watch_config: true,
            ..super::super::super::EngineConfig::default()
        };

        assert!(config_watcher_enabled(&signal_only));
        assert!(config_watcher_enabled(&file_only));
        assert!(!config_watcher_enabled(
            &super::super::super::EngineConfig::default()
        ));
    }
}

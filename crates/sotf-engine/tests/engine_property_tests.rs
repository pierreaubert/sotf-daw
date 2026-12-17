//! Property-based tests for `sotf-engine` core subsystems:
//! - Pure engine HFSM (`sotf_audio::engine::fsm`)
//! - Timeline `FadeCurve`, `Clip`, `Region`, `Transport`, `Timeline`, and `TimelineProcessor`
//! - `EmbeddedAudioEngine` processing and parameter invariants
//! - `PluginChain`, matrix presets/resizing, and dB/linear utilities
//! - Decoder parsers (`probe_file`, `DsfPcmDecoder`, `DffPcmDecoder`), `AudioSpec`, `DecodedAudio`
//! - `ReplayGainAnalyzer`, `compute_waveform`, feature planners, and `Project` round-trips

use proptest::prelude::*;
use serde_json::json;
use sotf_audio::decoder::dsd::{DffPcmDecoder, DsfPcmDecoder};
use sotf_audio::engine::fsm::{
    BuiltHostArtifact, ManagerEffect, ManagerInput, ManagerKernel, ManagerLifecycle,
    WorkerDeathKind,
};
use sotf_audio::engine::kernel::VirtualClock;
use sotf_audio::engine::sim::{EngineSim, SimClientCmd, SimFault, SimStep, SimWorker};
use sotf_audio::engine::{
    AudioEngine, DecoderAsyncError, DecoderResponse, ManagerCommand, PlaybackConfiguration,
    PlaybackStopAck, ProcessingResponse, ThreadEvent,
};
use sotf_audio::plugins::{
    PluginChain, PluginType, apply_matrix_preset, available_matrix_presets, db_to_linear,
    detect_matrix_preset, linear_to_db_string, resize_matrix,
};
use sotf_audio::project::{Project, TrackConfig};
use sotf_audio::replaygain::ReplayGainAnalyzer;
use sotf_audio::timeline::{
    Clip, FadeCurve, MidiTrack, Region, TestSynth, Timeline, TimelineProcessor, Transport,
};
use sotf_audio::waveform::{WAVEFORM_SAMPLES, compute_waveform};
use sotf_audio::{
    AudioDecoder, AudioSource, AudioSpec, DecodedAudio, DsdOutputMode, EmbeddedAudioEngine,
    EngineConfig, NetworkEndpointConfig, NetworkEndpointMode, OutputAccessMode, PluginConfig,
    SinkType, plan_dsd_output, plan_engine_features, plan_network_endpoint, plan_output_access,
    probe_file,
};
use sotf_audio_player_midi::sequencer::{MidiClip, MidiEvent, MidiRegion};

// ============================================================================
// 1. Authoritative ManagerKernel State-Machine Property Tests
// ============================================================================

#[derive(Debug, Clone)]
enum GenKernelOp {
    Play {
        track: u8,
        pos: Option<f64>,
        send_ok: bool,
    },
    Pause {
        send_ok: bool,
    },
    Resume {
        send_ok: bool,
    },
    Stop {
        send_ok: bool,
    },
    Seek {
        pos: f64,
        send_ok: bool,
    },
    QueueNext {
        track: u8,
        send_ok: bool,
    },
    CancelNext {
        send_ok: bool,
    },
    SetVolume {
        vol: f32,
        send_ok: bool,
    },
    Mute(bool),
    Bypass {
        bypass: bool,
        send_ok: bool,
    },
    UpdateChain,
    DecoderReplyOk,
    DecoderReplyErr {
        no_decoder: bool,
    },
    ProcessingReplyOk {
        ch: usize,
        rate: u32,
        latency: usize,
    },
    ProcessingReplyErr {
        stale_host: bool,
    },
    HostBuildDone {
        ch: usize,
        rate: u32,
        latency: usize,
        ok: bool,
    },
    StopAck {
        epoch_delta: i8,
        peak: f32,
    },
    ReconfReply {
        gen_delta: u64,
        rate: u32,
        ch: usize,
        ok: bool,
    },
    EventDrained {
        epoch_delta: i8,
        flush_delta: i8,
        peak: f32,
    },
    EventMeter {
        epoch_delta: i8,
        peak: f32,
    },
    EventPosition {
        attempt_delta: i8,
        pos: f64,
    },
    EventSeekComplete,
    AsyncDecoderError {
        attempt_delta: i8,
    },
    AdvanceTimeMs(u64),
    WorkerDied {
        worker_idx: u8,
        retained_peak: Option<f32>,
    },
    Shutdown,
    ShutdownComplete,
}

fn rate_strategy() -> impl Strategy<Value = u32> {
    prop::sample::select(vec![44_100u32, 48_000, 88_200, 96_000, 192_000])
}

fn finite_or_weird_f32() -> impl Strategy<Value = f32> {
    prop_oneof![
        4 => -2.0f32..4.0f32,
        1 => prop::sample::select(vec![0.0f32, -0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]),
    ]
}

fn kernel_op_strategy() -> impl Strategy<Value = GenKernelOp> {
    prop_oneof![
        3 => (0u8..4, prop::option::of(-10.0f64..300.0), any::<bool>())
            .prop_map(|(track, pos, send_ok)| GenKernelOp::Play { track, pos, send_ok }),
        2 => any::<bool>().prop_map(|send_ok| GenKernelOp::Pause { send_ok }),
        2 => any::<bool>().prop_map(|send_ok| GenKernelOp::Resume { send_ok }),
        2 => any::<bool>().prop_map(|send_ok| GenKernelOp::Stop { send_ok }),
        2 => (-10.0f64..300.0, any::<bool>()).prop_map(|(pos, send_ok)| GenKernelOp::Seek { pos, send_ok }),
        1 => (0u8..4, any::<bool>()).prop_map(|(track, send_ok)| GenKernelOp::QueueNext { track, send_ok }),
        1 => any::<bool>().prop_map(|send_ok| GenKernelOp::CancelNext { send_ok }),
        2 => (finite_or_weird_f32(), any::<bool>()).prop_map(|(vol, send_ok)| GenKernelOp::SetVolume { vol, send_ok }),
        1 => any::<bool>().prop_map(GenKernelOp::Mute),
        2 => (any::<bool>(), any::<bool>()).prop_map(|(bypass, send_ok)| GenKernelOp::Bypass { bypass, send_ok }),
        2 => Just(GenKernelOp::UpdateChain),
        3 => Just(GenKernelOp::DecoderReplyOk),
        2 => any::<bool>().prop_map(|no_decoder| GenKernelOp::DecoderReplyErr { no_decoder }),
        3 => (1usize..=8, rate_strategy(), 0usize..=2048).prop_map(|(ch, rate, latency)| GenKernelOp::ProcessingReplyOk { ch, rate, latency }),
        1 => any::<bool>().prop_map(|stale_host| GenKernelOp::ProcessingReplyErr { stale_host }),
        2 => (1usize..=8, rate_strategy(), 0usize..=2048, any::<bool>()).prop_map(|(ch, rate, latency, ok)| GenKernelOp::HostBuildDone { ch, rate, latency, ok }),
        2 => (-1i8..=1, finite_or_weird_f32()).prop_map(|(epoch_delta, peak)| GenKernelOp::StopAck { epoch_delta, peak }),
        2 => (1u64..4, rate_strategy(), 1usize..=8, any::<bool>()).prop_map(|(gen_delta, rate, ch, ok)| GenKernelOp::ReconfReply { gen_delta, rate, ch, ok }),
        2 => (-1i8..=1, -1i8..=0, finite_or_weird_f32()).prop_map(|(epoch_delta, flush_delta, peak)| GenKernelOp::EventDrained { epoch_delta, flush_delta, peak }),
        2 => (-1i8..=1, finite_or_weird_f32()).prop_map(|(epoch_delta, peak)| GenKernelOp::EventMeter { epoch_delta, peak }),
        2 => (-1i8..=1, 0.0f64..300.0).prop_map(|(attempt_delta, pos)| GenKernelOp::EventPosition { attempt_delta, pos }),
        1 => Just(GenKernelOp::EventSeekComplete),
        1 => (-1i8..=1).prop_map(|attempt_delta| GenKernelOp::AsyncDecoderError { attempt_delta }),
        3 => (10u64..=3000).prop_map(GenKernelOp::AdvanceTimeMs),
        1 => (0u8..3, prop::option::of(finite_or_weird_f32())).prop_map(|(worker_idx, retained_peak)| GenKernelOp::WorkerDied { worker_idx, retained_peak }),
        1 => Just(GenKernelOp::Shutdown),
        1 => Just(GenKernelOp::ShutdownComplete),
    ]
}

#[derive(Default)]
struct KernelHarnessState {
    next_cmd_id: u64,
    next_host_gen: u64,
    pending_dec_ops: Vec<u64>,
    pending_proc_ops: Vec<(u64, Option<u64>)>,
    pending_builds: Vec<u64>,
    pending_stops: Vec<u64>,
    pending_reconfs: Vec<u64>,
}

impl KernelHarnessState {
    fn pump_effects(
        &mut self,
        kernel: &mut ManagerKernel,
        initial: Vec<ManagerEffect>,
        send_ok: bool,
        clock: VirtualClock,
    ) {
        let mut queue = std::collections::VecDeque::from(initial);
        while let Some(eff) = queue.pop_front() {
            let follow = match eff {
                ManagerEffect::DispatchDecoder { op_id, .. }
                | ManagerEffect::ValidateAndDispatchQueueNext { op_id, .. } => {
                    if send_ok {
                        self.pending_dec_ops.push(op_id);
                        Some(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Ok(()),
                        })
                    } else {
                        Some(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Err("sim send fail".into()),
                        })
                    }
                }
                ManagerEffect::DispatchProcessing { op_id, .. } => {
                    if send_ok {
                        self.pending_proc_ops.push((op_id, None));
                        Some(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Ok(()),
                        })
                    } else {
                        Some(ManagerInput::DispatchOutcome {
                            op_id,
                            result: Err("sim proc fail".into()),
                        })
                    }
                }
                ManagerEffect::DispatchSimulatedHostCommit { op_id, .. }
                | ManagerEffect::DispatchHostCommit { op_id, .. } => {
                    if send_ok {
                        self.next_host_gen += 1;
                        let g = self.next_host_gen;
                        self.pending_proc_ops.push((op_id, Some(g)));
                        Some(ManagerInput::HostCommitDispatched {
                            op_id,
                            result: Ok(g),
                        })
                    } else {
                        Some(ManagerInput::HostCommitDispatched {
                            op_id,
                            result: Err("sim commit fail".into()),
                        })
                    }
                }
                ManagerEffect::DispatchPlayback { op_id, .. } => {
                    Some(ManagerInput::DispatchOutcome {
                        op_id,
                        result: if send_ok {
                            Ok(())
                        } else {
                            Err("sim playback fail".into())
                        },
                    })
                }
                ManagerEffect::DispatchPlaybackStop { stop_id } => {
                    if send_ok {
                        self.pending_stops.push(stop_id);
                        Some(ManagerInput::DispatchOutcome {
                            op_id: stop_id,
                            result: Ok(()),
                        })
                    } else {
                        Some(ManagerInput::DispatchOutcome {
                            op_id: stop_id,
                            result: Err("playback exited".into()),
                        })
                    }
                }
                ManagerEffect::DispatchPlaybackReconfigure { reconf_id, .. } => {
                    if send_ok {
                        self.pending_reconfs.push(reconf_id);
                        Some(ManagerInput::DispatchOutcome {
                            op_id: reconf_id,
                            result: Ok(()),
                        })
                    } else {
                        Some(ManagerInput::DispatchOutcome {
                            op_id: reconf_id,
                            result: Err("reconf send fail".into()),
                        })
                    }
                }
                ManagerEffect::SpawnHostBuild { build_id, .. } => {
                    self.pending_builds.push(build_id);
                    None
                }
                ManagerEffect::TryCancelProcessingOp { op_id }
                | ManagerEffect::TryCancelHostCommit { op_id, .. } => {
                    Some(ManagerInput::CancelOutcome {
                        op_id,
                        cancelled: send_ok,
                    })
                }
                ManagerEffect::TryCancelPlaybackReconfigure { reconf_id } => {
                    Some(ManagerInput::CancelOutcome {
                        op_id: reconf_id,
                        cancelled: true,
                    })
                }
                ManagerEffect::LoadConfigFile { op_id } => Some(ManagerInput::ConfigFileLoaded {
                    op_id,
                    result: Ok(Vec::new()),
                }),
                _ => None,
            };
            if let Some(next_in) = follow {
                let more = kernel.step(next_in, clock.now());
                queue.extend(more);
            }
        }
    }
}

fn shift_u64(base: u64, delta: i8) -> u64 {
    if delta < 0 {
        base.saturating_sub(u64::from(delta.unsigned_abs()))
    } else {
        base.saturating_add(delta as u64)
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // INVARIANT: Arbitrary ManagerKernel input/fault/timer interleavings preserve lifecycle
    // monotonicity, absorbing Terminated state, Poisoned confinement, monotonic counters,
    // gen_ahead_events == 0 under valid flush deltas, and finite latched peak values.
    #[test]
    fn fsm_invariants_hold_under_random_event_sequences(
        ops in prop::collection::vec(kernel_op_strategy(), 1..90),
        driver_mode in any::<bool>(),
    ) {
        let mut clock = VirtualClock::new();
        let cfg = EngineConfig {
            driver_mode,
            output_sample_rate: 48_000,
            input_channels: 2,
            output_channels: 2,
            ..EngineConfig::default()
        };
        let mut kernel = ManagerKernel::from_config(&cfg, clock.now());
        let mut harness = KernelHarnessState::default();

        let mut max_epoch = 0u64;
        let mut max_flushes = 0u64;
        let mut max_attempt = 0u64;
        let mut max_out_gen = 0u64;
        let mut poisoned_err: Option<String> = None;

        for op in ops {
            let was_terminated = kernel.lifecycle == ManagerLifecycle::Terminated;
            let was_poisoned = kernel.health.worker_death_poisoned;
            let was_shutting_down = matches!(kernel.lifecycle, ManagerLifecycle::ShuttingDown { .. });

            let src = |t: u8| AudioSource::File(format!("track_{t}.wav").into());
            let mut send_ok_flag = true;

            let input = match op {
                GenKernelOp::Play { track, pos, send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    let cmd = match pos {
                        Some(p) => ManagerCommand::PlayAt(src(track), p),
                        None => ManagerCommand::Play(src(track)),
                    };
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: cmd })
                }
                GenKernelOp::Pause { send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::Pause })
                }
                GenKernelOp::Resume { send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::Resume })
                }
                GenKernelOp::Stop { send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::Stop })
                }
                GenKernelOp::Seek { pos, send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::Seek(pos) })
                }
                GenKernelOp::QueueNext { track, send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::QueueNext(src(track)) })
                }
                GenKernelOp::CancelNext { send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::CancelNext })
                }
                GenKernelOp::SetVolume { vol, send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::SetVolume(vol) })
                }
                GenKernelOp::Mute(m) => {
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::Mute(m) })
                }
                GenKernelOp::Bypass { bypass, send_ok } => {
                    send_ok_flag = send_ok;
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command { id: harness.next_cmd_id, command: ManagerCommand::BypassProcessing(bypass) })
                }
                GenKernelOp::UpdateChain => {
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command {
                        id: harness.next_cmd_id,
                        command: ManagerCommand::UpdatePluginChain(vec![PluginConfig::new(
                            "gain",
                            json!({ "gain_db": 0.0 }),
                        )]),
                    })
                }
                GenKernelOp::DecoderReplyOk => harness
                    .pending_dec_ops
                    .pop()
                    .map(|op_id| ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Ok,
                    }),
                GenKernelOp::DecoderReplyErr { no_decoder } => harness
                    .pending_dec_ops
                    .pop()
                    .map(|op_id| ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Error(if no_decoder {
                            "No decoder".into()
                        } else {
                            "decode err".into()
                        }),
                    }),
                GenKernelOp::ProcessingReplyOk { ch, rate, latency } => harness
                    .pending_proc_ops
                    .pop()
                    .map(|(op_id, host_gen)| ManagerInput::ProcessingReply {
                        op_id,
                        response: match host_gen {
                            Some(g) => ProcessingResponse::PluginChainUpdated {
                                generation: g,
                                output_channels: ch,
                                output_sample_rate: rate,
                                previous_latency_samples: 0,
                                latency_samples: latency,
                                latency_changed: true,
                            },
                            None => ProcessingResponse::Ok,
                        },
                    }),
                GenKernelOp::ProcessingReplyErr { stale_host } => harness
                    .pending_proc_ops
                    .pop()
                    .map(|(op_id, _)| ManagerInput::ProcessingReply {
                        op_id,
                        response: ProcessingResponse::Error(if stale_host {
                            "stale prepared host update: active host changed before commit".into()
                        } else {
                            "proc err".into()
                        }),
                    }),
                GenKernelOp::HostBuildDone { ch, rate, latency, ok } => harness
                    .pending_builds
                    .pop()
                    .map(|build_id| ManagerInput::HostBuildCompleted {
                        build_id,
                        result: if ok {
                            Ok((
                                BuiltHostArtifact::Simulated {
                                    output_channels: ch,
                                    output_sample_rate: rate,
                                    latency_samples: latency,
                                },
                                Vec::new(),
                            ))
                        } else {
                            Err(sotf_audio::PluginBuildDiagnostic::host("build failed"))
                        },
                    }),
                GenKernelOp::StopAck { epoch_delta, peak } => harness
                    .pending_stops
                    .pop()
                    .map(|stop_id| ManagerInput::PlaybackStopAck {
                        stop_id,
                        ack: PlaybackStopAck {
                            epoch: shift_u64(kernel.transport.playback_epoch, epoch_delta),
                            epoch_peak_max: peak,
                        },
                    }),
                GenKernelOp::ReconfReply { gen_delta, rate, ch, ok } => harness
                    .pending_reconfs
                    .pop()
                    .map(|reconf_id| ManagerInput::PlaybackReconfigureReply {
                        reconf_id,
                        result: if ok {
                            Ok(PlaybackConfiguration {
                                sample_rate: rate,
                                channels: ch,
                                output_generation: kernel.output_health.playback_output_generation + gen_delta,
                            })
                        } else {
                            Err("reconf failed".into())
                        },
                    }),
                GenKernelOp::EventDrained { epoch_delta, flush_delta, peak } => {
                    Some(ManagerInput::ThreadEvent(ThreadEvent::PlaybackDrained {
                        epoch: shift_u64(kernel.transport.playback_epoch, epoch_delta),
                        epoch_peak_max: peak,
                        flush_gen: shift_u64(kernel.transport.flushes_sent, flush_delta),
                    }))
                }
                GenKernelOp::EventMeter { epoch_delta, peak } => {
                    Some(ManagerInput::ThreadEvent(ThreadEvent::PlaybackOutputMeter {
                        peak_linear: peak,
                        clipping_detected: peak > 1.0,
                        epoch: shift_u64(kernel.transport.playback_epoch, epoch_delta),
                    }))
                }
                GenKernelOp::EventPosition { attempt_delta, pos } => {
                    Some(ManagerInput::ThreadEvent(ThreadEvent::DecoderTagged {
                        attempt: shift_u64(kernel.transport.decoder_attempt, attempt_delta),
                        event: Box::new(ThreadEvent::PositionUpdate(pos)),
                    }))
                }
                GenKernelOp::EventSeekComplete => {
                    Some(ManagerInput::ThreadEvent(ThreadEvent::SeekComplete))
                }
                GenKernelOp::AsyncDecoderError { attempt_delta } => {
                    Some(ManagerInput::DecoderAsyncErrors(vec![DecoderAsyncError {
                        attempt: shift_u64(kernel.transport.decoder_attempt, attempt_delta),
                        message: "async decode fail".into(),
                    }]))
                }
                GenKernelOp::AdvanceTimeMs(ms) => {
                    clock.advance(std::time::Duration::from_millis(ms));
                    Some(ManagerInput::Tick)
                }
                GenKernelOp::WorkerDied { worker_idx, retained_peak } => {
                    let worker = ["decoder", "processing", "playback"][usize::from(worker_idx) % 3];
                    Some(ManagerInput::WorkerDied {
                        worker,
                        kind: WorkerDeathKind::Panicked,
                        retained_peak,
                    })
                }
                GenKernelOp::Shutdown => {
                    harness.next_cmd_id += 1;
                    Some(ManagerInput::Command {
                        id: harness.next_cmd_id,
                        command: ManagerCommand::Shutdown,
                    })
                }
                GenKernelOp::ShutdownComplete => Some(ManagerInput::ShutdownComplete),
            };

            let Some(input) = input else { continue };
            let effects = kernel.step(input, clock.now());
            if was_terminated {
                prop_assert_eq!(kernel.lifecycle, ManagerLifecycle::Terminated);
                prop_assert!(effects.is_empty(), "Terminated must emit no effects");
                continue;
            }
            harness.pump_effects(&mut kernel, effects, send_ok_flag, clock);

            if was_shutting_down {
                let valid_after_shutdown = matches!(
                    kernel.lifecycle,
                    ManagerLifecycle::ShuttingDown { .. } | ManagerLifecycle::Terminated
                );
                prop_assert!(valid_after_shutdown);
            }
            if was_poisoned {
                prop_assert!(kernel.health.worker_death_poisoned);
                if let Some(ref expected_err) = poisoned_err {
                    // Only a subsequent worker death or quarantine is allowed to update a death record;
                    // warnings, drains, stops, and async errors never clear or overwrite it.
                    prop_assert!(kernel.health.last_error.is_some(), "poison last_error cleared! was {expected_err}");
                }
            }
            if kernel.health.worker_death_poisoned && poisoned_err.is_none() {
                poisoned_err = kernel.health.last_error.clone();
            }

            prop_assert!(kernel.transport.playback_epoch >= max_epoch);
            max_epoch = kernel.transport.playback_epoch;

            prop_assert!(kernel.transport.flushes_sent >= max_flushes);
            max_flushes = kernel.transport.flushes_sent;

            prop_assert!(kernel.transport.decoder_attempt >= max_attempt);
            max_attempt = kernel.transport.decoder_attempt;

            prop_assert!(kernel.output_health.playback_output_generation >= max_out_gen);
            max_out_gen = kernel.output_health.playback_output_generation;

            prop_assert_eq!(kernel.transport.gen_ahead_events, 0);
            prop_assert!(
                kernel.telemetry.playback_peak_max_linear.is_finite()
                    && kernel.telemetry.playback_peak_max_linear >= 0.0,
                "latched peak_max must stay finite and >= 0, got {}",
                kernel.telemetry.playback_peak_max_linear
            );
            prop_assert!(
                kernel.control.volume.is_finite() && (0.0..=1.0).contains(&kernel.control.volume),
                "stored volume must stay in [0.0, 1.0], got {}",
                kernel.control.volume
            );
        }
    }

    // INVARIANT: Stale worker events (epoch < playback_epoch or attempt < decoder_attempt)
    // never corrupt active transport state or latched peak values.
    #[test]
    fn fsm_fences_out_stale_worker_events(
        num_plays in 2usize..6,
        stale_peak in 0.1f32..10.0,
        stale_pos in 1.0f64..100.0,
    ) {
        let clock = VirtualClock::new();
        let mut kernel = ManagerKernel::from_config(&EngineConfig::default(), clock.now());

        for i in 0..num_plays {
            let eff = kernel.step(
                ManagerInput::Command {
                    id: (i + 1) as u64,
                    command: ManagerCommand::Play(AudioSource::File(format!("t{i}.wav").into())),
                },
                clock.now(),
            );
            let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
                unreachable!();
            };
            kernel.step(ManagerInput::DispatchOutcome { op_id, result: Ok(()) }, clock.now());
            let eff = kernel.step(
                ManagerInput::DecoderReply { op_id, response: DecoderResponse::Ok },
                clock.now(),
            );
            let ManagerEffect::DispatchPlayback { op_id: res_op, .. } = eff[0] else {
                unreachable!();
            };
            kernel.step(ManagerInput::DispatchOutcome { op_id: res_op, result: Ok(()) }, clock.now());
        }

        let active_epoch = kernel.transport.playback_epoch;
        let active_attempt = kernel.transport.decoder_attempt;
        let snapshot = kernel.project_engine_state();

        let stale_epoch = active_epoch - 1;
        let stale_attempt = active_attempt - 1;

        for stale in [
            ThreadEvent::PlaybackOutputMeter {
                peak_linear: stale_peak,
                clipping_detected: true,
                epoch: stale_epoch,
            },
            ThreadEvent::PlaybackDrained {
                epoch: stale_epoch,
                epoch_peak_max: stale_peak,
                flush_gen: kernel.transport.flushes_sent,
            },
            ThreadEvent::DecoderTagged {
                attempt: stale_attempt,
                event: Box::new(ThreadEvent::PositionUpdate(stale_pos)),
            },
            ThreadEvent::DecoderTagged {
                attempt: stale_attempt,
                event: Box::new(ThreadEvent::DecoderGaplessTransition(AudioSource::File("stale.wav".into()))),
            },
        ] {
            let effects = kernel.step(ManagerInput::ThreadEvent(stale), clock.now());
            prop_assert!(effects.is_empty());
        }

        let after = kernel.project_engine_state();
        prop_assert_eq!(after.playback_state, sotf_audio::PlaybackState::Playing);
        prop_assert_eq!(after.playback_epoch, snapshot.playback_epoch);
        prop_assert_eq!(after.current_source, snapshot.current_source);
        prop_assert_eq!(after.position, snapshot.position);
        prop_assert_eq!(after.playback_peak_max_linear, 0.0);
    }
}

// ============================================================================
// 2. Timeline FadeCurve, Clip, Region, and Transport Property Tests
// ============================================================================

fn fade_curve_strategy() -> impl Strategy<Value = FadeCurve> {
    prop::sample::select(vec![
        FadeCurve::Linear,
        FadeCurve::EqualPower,
        FadeCurve::SCurve,
    ])
}

#[derive(Debug, Clone)]
enum TransportOp {
    Play,
    Pause,
    Stop,
    Advance(usize),
    Seek(u64),
    SeekSeconds(f64),
    SetLoop(Option<(u64, u64)>),
}

fn transport_op_strategy() -> impl Strategy<Value = TransportOp> {
    prop_oneof![
        2 => Just(TransportOp::Play),
        2 => Just(TransportOp::Pause),
        1 => Just(TransportOp::Stop),
        4 => (0usize..=10_000).prop_map(TransportOp::Advance),
        2 => (0u64..=1_000_000).prop_map(TransportOp::Seek),
        2 => prop_oneof![
            3 => -5.0f64..30.0,
            1 => prop::sample::select(vec![f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0]),
        ].prop_map(TransportOp::SeekSeconds),
        2 => prop::option::of((0u64..=100_000, 0u64..=200_000)).prop_map(TransportOp::SetLoop),
    ]
}

proptest! {
    // INVARIANT: FadeCurve::eval is bounded in [0, 1], monotonic, and hits endpoints 0 and 1.
    #[test]
    fn fade_curve_eval_bounded_and_monotonic(
        curve in fade_curve_strategy(),
        a in -2.0f32..3.0,
        b in -2.0f32..3.0,
    ) {
        let lo = a.min(b);
        let hi = a.max(b);
        let v_lo = curve.eval(lo);
        let v_hi = curve.eval(hi);
        prop_assert!(v_lo.is_finite() && (0.0..=1.0).contains(&v_lo));
        prop_assert!(v_hi.is_finite() && (0.0..=1.0).contains(&v_hi));
        prop_assert!(v_lo <= v_hi + 1e-6, "non-monotonic: eval({lo})={v_lo} > eval({hi})={v_hi}");
        prop_assert!((curve.eval(0.0) - 0.0).abs() < 1e-6);
        prop_assert!((curve.eval(1.0) - 1.0).abs() < 1e-6);

        if curve == FadeCurve::EqualPower {
            let t = lo.clamp(0.0, 1.0);
            let power = curve.eval(t).powi(2) + curve.eval(1.0 - t).powi(2);
            prop_assert!((power - 1.0).abs() < 1e-5, "equal power violated: {power}");
        }
    }

    // INVARIANT: Clip::fade_gain_at never panics, always stays finite in [0, 1],
    // reaches 0 at/past effective_dur when fade_out > 0, and equals 1 when no fades.
    #[test]
    fn clip_fade_gain_at_never_panics_and_is_bounded(
        duration in 0u64..=200_000,
        fade_in in 0u64..=250_000,
        fade_out in 0u64..=250_000,
        stretch in 0.25f64..=4.0,
        pos in 0u64..=300_000,
        curve in fade_curve_strategy(),
    ) {
        let mut clip = Clip::new(AudioSource::Driver, duration);
        clip.fade_in_samples = fade_in;
        clip.fade_out_samples = fade_out;
        clip.time_stretch_ratio = stretch;
        clip.fade_curve = curve;

        let g = clip.fade_gain_at(pos);
        prop_assert!(g.is_finite() && (0.0..=1.0).contains(&g), "invalid fade gain {g}");

        let eff = clip.effective_duration_samples();
        if fade_out > 0 && pos >= eff {
            prop_assert_eq!(g, 0.0, "fade_out must be 0 at/past effective_dur");
        }
        if fade_in > 0 && pos == 0 {
            prop_assert_eq!(g, 0.0, "fade_in must be 0 at pos == 0");
        }
        if fade_in == 0 && fade_out == 0 {
            prop_assert_eq!(g, 1.0);
        }

        // Also test extreme u64::MAX position (must not underflow).
        let g_max = clip.fade_gain_at(u64::MAX);
        prop_assert!(g_max.is_finite() && (0.0..=1.0).contains(&g_max));
    }

    // INVARIANT: Region::overlaps matches half-open interval intersection [start, end) ∩ [q, q+len).
    #[test]
    fn region_bounds_consistent(
        start in 0u64..=1_000_000,
        duration in 0u64..=1_000_000,
        q_start in 0u64..=2_000_000,
        q_len in 0u64..=500_000,
    ) {
        let region = Region::new(Clip::new(AudioSource::Driver, duration), start);
        let end = region.end_samples();
        prop_assert_eq!(end, start + duration);
        let expected_overlap = start < (q_start + q_len) && end > q_start;
        prop_assert_eq!(region.overlaps(q_start, q_len), expected_overlap);
    }

    // INVARIANT: Transport state machine preserves pause immobility, stop reset,
    // loop range confinement, and beat/sample round-trip accuracy.
    #[test]
    fn transport_state_machine_invariants(
        sample_rate in rate_strategy(),
        tempo_bpm in 30.0f64..=240.0,
        ops in prop::collection::vec(transport_op_strategy(), 1..60),
    ) {
        let mut t = Transport::new(sample_rate);
        t.tempo_bpm = tempo_bpm;

        for op in ops {
            match op {
                TransportOp::Play => {
                    t.play();
                    prop_assert!(t.playing);
                }
                TransportOp::Pause => {
                    t.pause();
                    prop_assert!(!t.playing);
                }
                TransportOp::Stop => {
                    t.stop();
                    prop_assert!(!t.playing);
                    prop_assert_eq!(t.position_samples, 0);
                }
                TransportOp::Advance(frames) => {
                    let before = t.position_samples;
                    t.advance(frames);
                    if !t.playing {
                        prop_assert_eq!(t.position_samples, before);
                    } else if let Some((lo, hi)) = t.loop_range
                        && hi > lo
                        && before.saturating_add(frames as u64) >= hi
                    {
                        prop_assert!(
                            t.position_samples >= lo && t.position_samples < hi,
                            "loop wrap out of bounds: pos={} not in [{}, {})",
                            t.position_samples,
                            lo,
                            hi
                        );
                    }
                }
                TransportOp::Seek(pos) => {
                    t.seek(pos);
                    prop_assert_eq!(t.position_samples, pos);
                }
                TransportOp::SeekSeconds(sec) => {
                    t.seek_seconds(sec);
                    if !sec.is_finite() || sec <= 0.0 {
                        prop_assert_eq!(t.position_samples, 0);
                    }
                }
                TransportOp::SetLoop(range) => {
                    t.set_loop(range);
                    prop_assert_eq!(t.loop_range, range);
                }
            }
            prop_assert!(t.position_seconds().is_finite());
        }

        // Beat <-> sample round-trip within 1 sample.
        let beats = 4.5f64;
        let samples = t.beats_to_samples(beats);
        let back_beats = t.samples_to_beats(samples);
        let max_err_beats = tempo_bpm / (60.0 * f64::from(sample_rate));
        prop_assert!(
            (back_beats - beats).abs() <= max_err_beats + 1e-9,
            "beat round-trip error too large: {beats} -> {samples} -> {back_beats}"
        );
    }
}

// ============================================================================
// 3. Timeline & TimelineProcessor Multi-Track DSP Property Tests
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    // INVARIANT: Multi-track MIDI timeline rendering produces finite audio,
    // muting all tracks yields exact silence, and repeated render_all() is deterministic.
    #[test]
    fn timeline_midi_render_finite_deterministic_and_mute_silent(
        out_ch in prop::sample::select(vec![1usize, 2, 4]),
        track_ch in prop::sample::select(vec![1usize, 2]),
        frame_size in prop::sample::select(vec![32usize, 64, 128]),
        note in 36u8..=84,
        vel in 20u8..=127,
        dur_frames in 64u64..=320,
        vol in 0.0f32..=1.0,
        pan in -1.0f32..=1.0,
        all_muted in any::<bool>(),
    ) {
        let sr = 48_000u32;
        let mut tl = Timeline::new(out_ch, sr, frame_size);

        let mut clip = MidiClip::new(dur_frames);
        clip.add_event(MidiEvent::note_on(0, 0, note, vel));
        clip.add_event(MidiEvent::note_off(dur_frames.saturating_sub(8), 0, note));
        clip.sort();
        let region = MidiRegion::new(clip, 0);

        let synth = Box::new(TestSynth::new(track_ch, sr));
        let mut track = MidiTrack::new("synth", synth, sr);
        track.volume = vol;
        track.pan = pan;
        track.muted = all_muted;
        track.add_region(region);
        tl.add_midi_track(track);
        tl.build().unwrap();

        let mut proc = TimelineProcessor::new(tl);
        let first = proc.render_all().unwrap();
        let second = proc.render_all().unwrap();

        prop_assert!(!first.is_empty(), "non-empty timeline must render samples");
        prop_assert_eq!(first.len() % out_ch, 0);
        prop_assert!(first.iter().all(|s| s.is_finite()), "non-finite sample rendered");
        if all_muted || vol == 0.0 {
            prop_assert!(
                first.iter().all(|&s| s == 0.0),
                "muted/zero-volume track must output exact silence"
            );
        }
        prop_assert_eq!(first, second, "render_all must be repeatable after seek(0)");
    }
}

// ============================================================================
// 4. EmbeddedAudioEngine Property Tests
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    // INVARIANT: EmbeddedAudioEngine with gain/delay/limiter/matrix chains produces
    // finite audio, exact output frame counts, and cleanly rejects misaligned/oversized blocks.
    #[test]
    fn embedded_engine_processes_finite_audio_and_validates_bounds(
        channels in prop::sample::select(vec![1usize, 2, 4]),
        sample_rate in prop::sample::select(vec![44_100u32, 48_000]),
        max_frames in prop::sample::select(vec![64usize, 128, 256]),
        block_frames in 1usize..=64,
        gain_db in -24.0f64..=12.0,
        amp in -0.9f32..=0.9,
        start_pos in 0u64..=100_000,
    ) {
        let block_frames = block_frames.min(max_frames);
        let config = EngineConfig {
            frame_size: max_frames,
            output_sample_rate: sample_rate,
            input_channels: channels,
            output_channels: channels,
            plugins: vec![
                PluginConfig::new("gain", json!({ "gain_db": gain_db })),
                PluginConfig::new("limiter", json!({ "threshold_db": -1.0, "release_ms": 50.0 })),
            ],
            ..Default::default()
        };

        let (mut engine, _diags) = EmbeddedAudioEngine::new(&config).unwrap();
        let input: Vec<f32> = (0..block_frames * channels)
            .map(|i| amp * ((i as f32 * 0.13).sin()))
            .collect();
        let mut output = vec![0.0f32; block_frames * channels];

        let rendered = engine.process_at(start_pos, &input, &mut output).unwrap();
        prop_assert_eq!(rendered, block_frames);
        prop_assert!(output.iter().all(|s| s.is_finite()), "non-finite output from embedded engine");

        // Oversized block must error cleanly rather than panicking.
        let oversized_in = vec![0.0f32; (max_frames + 1) * channels];
        let mut oversized_out = vec![0.0f32; (max_frames + 1) * channels];
        prop_assert!(engine.process_at(0, &oversized_in, &mut oversized_out).is_err());

        // Misaligned input length must error cleanly when channels > 1.
        if channels > 1 {
            let misaligned = vec![0.0f32; channels + 1];
            prop_assert!(engine.process_at(0, &misaligned, &mut output).is_err());
        }
    }
}

// ============================================================================
// 5. PluginChain, Matrix Presets/Resize, and Utility Property Tests
// ============================================================================

proptest! {
    // INVARIANT: Every preset in available_matrix_presets(in_ch, out_ch) round-trips
    // through apply_matrix_preset -> detect_matrix_preset.
    #[test]
    fn matrix_preset_apply_and_detect_roundtrip(
        in_ch in 1usize..=8,
        out_ch in 1usize..=8,
    ) {
        let presets = available_matrix_presets(in_ch, out_ch);
        prop_assert!(presets.contains(&"Identity"));
        for preset in presets {
            let mut matrix = vec![0.0f32; in_ch * out_ch];
            apply_matrix_preset(in_ch, out_ch, &mut matrix, preset);
            let detected = detect_matrix_preset(in_ch, out_ch, &matrix);
            prop_assert_eq!(
                detected,
                preset,
                "preset mismatch for {}x{}: applied {}, detected {}",
                in_ch,
                out_ch,
                preset,
                detected
            );
        }
    }

    // INVARIANT: resize_matrix produces exact new_in * new_out length, preserves
    // overlapping entries, and initializes expanded diagonal to 1.0 and off-diagonal to 0.0.
    #[test]
    fn resize_matrix_preserves_overlap_and_fills_identity(
        old_in in 1usize..=6,
        old_out in 1usize..=6,
        new_in in 1usize..=6,
        new_out in 1usize..=6,
        seed_val in -2.0f32..=2.0,
    ) {
        let orig: Vec<f32> = (0..old_in * old_out)
            .map(|i| seed_val + (i as f32) * 0.01)
            .collect();
        let mut matrix = orig.clone();
        resize_matrix(&mut matrix, old_in, old_out, new_in, new_out);
        prop_assert_eq!(matrix.len(), new_in * new_out);

        for out in 0..new_out {
            for inp in 0..new_in {
                let got = matrix[out * new_in + inp];
                if out < old_out && inp < old_in {
                    prop_assert_eq!(got, orig[out * old_in + inp]);
                } else {
                    let expected = if inp == out { 1.0 } else { 0.0 };
                    prop_assert_eq!(got, expected);
                }
            }
        }
    }

    // INVARIANT: db_to_linear is strictly positive and monotonic; linear_to_db_string never panics.
    #[test]
    fn db_linear_utilities_monotonic_and_total(
        db_a in -120.0f32..=36.0,
        db_b in -120.0f32..=36.0,
        weird_lin in finite_or_weird_f32(),
    ) {
        let lo = db_a.min(db_b);
        let hi = db_a.max(db_b);
        let lin_lo = db_to_linear(lo);
        let lin_hi = db_to_linear(hi);
        prop_assert!(lin_lo.is_finite() && lin_lo > 0.0);
        prop_assert!(lin_hi.is_finite() && lin_hi > 0.0);
        prop_assert!(lin_lo <= lin_hi);

        let s = linear_to_db_string(weird_lin);
        prop_assert!(!s.is_empty());
    }

    // INVARIANT: PluginChain add/toggle/move/remove operations preserve length & valid channel count.
    #[test]
    fn plugin_chain_mutations_maintain_consistency(
        types in prop::collection::vec(
            prop::sample::select(vec![
                PluginType::Gain,
                PluginType::EQ,
                PluginType::Compressor,
                PluginType::Limiter,
                PluginType::Gate,
                PluginType::Delay,
                PluginType::Matrix,
                PluginType::ChannelMuteSolo,
            ]),
            1..8,
        ),
        input_ch in 1usize..=6,
        toggle_idx in 0usize..10,
        move_from in 0usize..10,
        move_to in 0usize..10,
    ) {
        let mut chain = PluginChain::new();
        chain.set_input_channels(input_ch);
        for ty in &types {
            let _ = chain.add_plugin(ty);
        }
        let n = chain.len();
        prop_assert_eq!(n, types.len());

        if toggle_idx < n {
            let before = chain.get_plugin(toggle_idx).unwrap().enabled;
            chain.toggle_plugin(toggle_idx);
            let after = chain.get_plugin(toggle_idx).unwrap().enabled;
            prop_assert_ne!(before, after);
        }

        if move_from < n && move_to < n {
            chain.move_plugin(move_from, move_to);
            prop_assert_eq!(chain.len(), n);
        }

        prop_assert!(chain.output_channels() >= 1);
        let configs = chain.to_plugin_configs(48_000.0);
        prop_assert!(configs.len() <= n);
    }
}

// ============================================================================
// 6. Decoders, AudioSpec, DecodedAudio, Feature Planners & Project Tests
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    // INVARIANT: Arbitrary bytes never panic in probe_file, DsfPcmDecoder, or DffPcmDecoder.
    #[test]
    fn decoder_parsers_never_panic_on_arbitrary_bytes(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
        ext in prop::sample::select(vec!["wav", "dsf", "dff", "flac", "mp3", "ogg"]),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("fuzz.{ext}"));
        std::fs::write(&path, &bytes).unwrap();

        let _ = probe_file(&path);
        match ext {
            "dsf" => {
                if let Ok(mut dec) = DsfPcmDecoder::new(&path) {
                    let _ = dec.decode_next();
                }
            }
            "dff" => {
                if let Ok(mut dec) = DffPcmDecoder::new(&path) {
                    let _ = dec.decode_next();
                }
            }
            _ => {}
        }
    }

    // INVARIANT: AudioSpec and DecodedAudio arithmetic is consistent.
    #[test]
    fn audio_spec_and_decoded_audio_invariants(
        sample_rate in rate_strategy(),
        channels in 1u16..=8,
        frames in 0usize..=256,
        total_frames in prop::option::of(0u64..=10_000_000),
    ) {
        let spec = AudioSpec {
            sample_rate,
            channels,
            bits_per_sample: 24,
            total_frames,
        };
        prop_assert_eq!(spec.bytes_per_frame(), u32::from(channels) * 3);
        match total_frames {
            None => prop_assert!(spec.duration().is_none()),
            Some(tf) => {
                let d = spec.duration().unwrap().as_secs_f64();
                prop_assert!(d.is_finite() && d >= 0.0);
                prop_assert!((d - (tf as f64 / f64::from(sample_rate))).abs() < 1e-6);
            }
        }

        let mut decoded = DecodedAudio::new(spec);
        decoded.samples.resize(frames * usize::from(channels), 0.25);
        prop_assert_eq!(decoded.frame_count(), frames);
        prop_assert_eq!(decoded.to_bytes_f32_le().len(), decoded.samples.len() * 4);
        decoded.clear();
        prop_assert!(decoded.is_empty());
        prop_assert_eq!(decoded.frame_count(), 0);
    }

    // INVARIANT: Feature planners are total, deterministic, and coherent with EngineConfig.
    #[test]
    fn feature_planners_coherent_and_deterministic(
        output_access in prop::sample::select(vec![
            OutputAccessMode::Shared,
            OutputAccessMode::ExclusivePreferred,
            OutputAccessMode::ExclusiveRequired,
        ]),
        dsd_output in prop::sample::select(vec![
            DsdOutputMode::Disabled,
            DsdOutputMode::PcmDecode,
            DsdOutputMode::DopPreferred,
            DsdOutputMode::NativePreferred,
        ]),
        net_mode in prop::sample::select(vec![
            NetworkEndpointMode::Disabled,
            NetworkEndpointMode::HttpEndpoint,
        ]),
        port in 0u16..=65535,
        device in prop::option::of(prop::sample::select(vec![
            "Built-in Output".to_string(),
            "ASIO:Test".to_string(),
            "ALSA:hw:0,0".to_string(),
        ])),
    ) {
        let cfg = EngineConfig {
            output_access,
            dsd_output,
            output_device: device.clone(),
            network_endpoint: NetworkEndpointConfig {
                mode: net_mode,
                bind_addr: "127.0.0.1".to_string(),
                port,
            },
            ..Default::default()
        };
        let plan_a = plan_engine_features(&cfg);
        let plan_b = plan_engine_features(&cfg);
        prop_assert_eq!(&plan_a, &plan_b);
        prop_assert_eq!(plan_a.output_access, plan_output_access(output_access, device.as_deref()));
        prop_assert_eq!(plan_a.dsd_output, plan_dsd_output(dsd_output));
        prop_assert_eq!(plan_a.network_endpoint, plan_network_endpoint(&cfg.network_endpoint));
    }

    // INVARIANT: Project JSON round-trip preserves name, sample rate, and tracks.
    #[test]
    fn project_serde_roundtrip(
        name in "[a-zA-Z0-9 _-]{1,24}",
        sample_rate in rate_strategy(),
        num_tracks in 0usize..=6,
    ) {
        let mut proj = Project::new(&name, sample_rate);
        for i in 0..num_tracks {
            proj.tracks.push(TrackConfig::new(format!("Track {i}"), (i % 4) + 1));
        }
        let json = serde_json::to_string(&proj).unwrap();
        let decoded: Project = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(decoded.name, proj.name);
        prop_assert_eq!(decoded.sample_rate, proj.sample_rate);
        prop_assert_eq!(decoded.tracks.len(), proj.tracks.len());
    }
}

// ============================================================================
// 7. ReplayGain & Waveform Property Tests
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    // INVARIANT: compute_waveform always produces WAVEFORM_SAMPLES entries and zeros for silence.
    #[test]
    fn waveform_length_and_silence_invariant(
        frames in 1usize..=2048,
        amp in 0.0f32..=1.0,
    ) {
        let samples: Vec<f32> = (0..frames)
            .map(|i| amp * ((i as f32 * 0.07).sin()))
            .collect();
        let wf = compute_waveform(&samples);
        prop_assert_eq!(wf.len(), WAVEFORM_SAMPLES);
        if amp == 0.0 {
            prop_assert!(wf.iter().all(|&b| b == 0), "silence must produce all-zero waveform");
        }
    }

    // INVARIANT: ReplayGainAnalyzer produces finite gain and non-negative finite peak.
    #[test]
    fn replaygain_analyzer_produces_finite_results(
        channels in prop::sample::select(vec![1u32, 2]),
        sample_rate in prop::sample::select(vec![44_100u32, 48_000]),
        amp in 0.01f32..=0.95,
    ) {
        let mut analyzer = ReplayGainAnalyzer::new(channels, sample_rate).unwrap();
        // Feed 0.5 seconds of sine wave so gating blocks are populated.
        let frames = (sample_rate / 2) as usize;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for n in 0..frames {
            let s = amp * (std::f32::consts::TAU * 440.0 * n as f32 / sample_rate as f32).sin();
            for _ in 0..channels {
                samples.push(s);
            }
        }
        analyzer.add_frames_f32(&samples).unwrap();
        let info = analyzer.finalize().unwrap();
        prop_assert!(info.gain.is_finite(), "ReplayGain must be finite, got {}", info.gain);
        prop_assert!(info.peak.is_finite() && info.peak >= 0.0, "peak must be finite >= 0");
    }
}

// ============================================================================
// 8. Multi-Kernel EngineSim State-Machine & Differential Equivalence Tests
// ============================================================================

fn sim_step_strategy() -> impl Strategy<Value = SimStep> {
    prop_oneof![
        3 => (1u32..=6).prop_map(|track_id| SimStep::Client(SimClientCmd::Play { track_id })),
        2 => (1u32..=6, 0.0f64..30.0).prop_map(|(track_id, position)| {
            SimStep::Client(SimClientCmd::PlayAt { track_id, position })
        }),
        2 => Just(SimStep::Client(SimClientCmd::Pause)),
        2 => Just(SimStep::Client(SimClientCmd::Resume)),
        2 => (0.0f64..30.0).prop_map(|p| SimStep::Client(SimClientCmd::Seek(p))),
        2 => Just(SimStep::Client(SimClientCmd::Stop)),
        2 => prop_oneof![
            3 => 0.0f32..=1.0f32,
            1 => prop::sample::select(vec![-0.5, 1.5, f32::NAN, f32::INFINITY]),
        ].prop_map(|v| SimStep::Client(SimClientCmd::SetVolume(v))),
        1 => prop::bool::ANY.prop_map(|m| SimStep::Client(SimClientCmd::SetMute(m))),
        1 => prop::bool::ANY.prop_map(|b| SimStep::Client(SimClientCmd::Bypass(b))),
        2 => prop::sample::select(vec![1usize, 2, 6]).prop_map(|channels| {
            SimStep::Client(SimClientCmd::UpdateChain {
                channels,
                sample_rate: 48_000,
            })
        }),
        4 => Just(SimStep::ManagerEvent),
        3 => Just(SimStep::ManagerDeadline),
        4 => Just(SimStep::DecoderCommand),
        4 => (0.0f32..=1.8f32).prop_map(|peak| SimStep::DecoderProduce { peak }),
        3 => Just(SimStep::ProcessingCommand),
        3 => Just(SimStep::ProcessingMessage),
        4 => Just(SimStep::PlaybackCommand),
        4 => Just(SimStep::PlaybackMessage),
        4 => prop::sample::select(vec![16usize, 32, 64]).prop_map(|frames| {
            SimStep::PlaybackCallback { frames }
        }),
        2 => Just(SimStep::PlaybackTelemetry),
        3 => Just(SimStep::PlaybackQuiesce),
        2 => Just(SimStep::PlaybackRecovery),
        3 => prop::bool::ANY.prop_map(|succeed| SimStep::HostBuildComplete { succeed }),
        2 => prop::sample::select(vec![10u64, 50, 120, 600, 2100]).prop_map(|ms| {
            SimStep::Fault(SimFault::AdvanceTimeMs(ms))
        }),
        1 => Just(SimStep::Fault(SimFault::DropNextTelemetry)),
        1 => Just(SimStep::Fault(SimFault::InjectStreamError)),
        1 => Just(SimStep::Fault(SimFault::InjectXrun)),
        1 => Just(SimStep::Fault(SimFault::ForceDecoderErrorOnce)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    // INVARIANT: Across arbitrary interleavings of all 4 production kernels, queue delays,
    // dropped telemetry, stream errors, and failed host builds, every EngineSim invariant holds
    // on every micro-step and quiesces cleanly after Shutdown.
    #[test]
    fn engine_sim_adversarial_interleaving_preserves_all_invariants(
        steps in prop::collection::vec(sim_step_strategy(), 1..80),
        kill_worker in prop::option::of(prop::sample::select(vec![
            SimWorker::Decoder,
            SimWorker::Processing,
            SimWorker::Playback,
        ])),
    ) {
        let mut sim = EngineSim::new();
        for step in steps {
            sim.step(step).unwrap();
        }
        if let Some(worker) = kill_worker {
            sim.step(SimStep::Fault(SimFault::KillWorker(worker))).unwrap();
            let poison_err = sim.state().last_error.clone();
            sim.step(SimStep::Client(SimClientCmd::Play { track_id: 99 })).unwrap();
            prop_assert_eq!(sim.state().last_error, poison_err);
        }
        sim.step(SimStep::Client(SimClientCmd::Shutdown)).unwrap();
        sim.quiesce(64).unwrap();
        prop_assert_eq!(sim.manager.lifecycle, ManagerLifecycle::Terminated);
    }
}

#[test]
fn engine_sim_matches_live_lab_null_audio_engine_at_quiescent_barriers() {
    let config = EngineConfig {
        sink_type: SinkType::LabNull,
        driver_mode: true,
        input_channels: 2,
        output_channels: 2,
        output_sample_rate: 48_000,
        ..EngineConfig::default()
    };

    let mut sim = EngineSim::with_config(&config, Default::default());
    let engine = AudioEngine::new(config).expect("LabNull AudioEngine should start");

    // Initial state equivalence
    let sim_s = sim.state();
    let live_s = engine.get_state();
    assert_eq!(sim_s.volume, live_s.volume);
    assert_eq!(sim_s.muted, live_s.muted);
    assert_eq!(sim_s.processing_bypassed, live_s.processing_bypassed);
    assert_eq!(sim_s.num_channels, live_s.num_channels);
    assert_eq!(sim_s.sample_rate, live_s.sample_rate);

    // Barrier 1: SetVolume + Mute + Bypass
    sim.step(SimStep::Client(SimClientCmd::SetVolume(0.42)))
        .unwrap();
    sim.step(SimStep::Client(SimClientCmd::SetMute(true)))
        .unwrap();
    sim.step(SimStep::Client(SimClientCmd::Bypass(true)))
        .unwrap();
    sim.quiesce(32).unwrap();

    engine.set_volume(0.42).unwrap();
    engine.set_mute(true).unwrap();
    engine.set_bypass(true).unwrap();

    let sim_s = sim.state();
    let live_s = engine.get_state();
    assert!((sim_s.volume - live_s.volume).abs() < 1e-6);
    assert_eq!(sim_s.muted, live_s.muted);
    assert_eq!(sim_s.processing_bypassed, live_s.processing_bypassed);

    // Barrier 2: Pause + Resume in driver mode
    sim.step(SimStep::Client(SimClientCmd::Pause)).unwrap();
    sim.quiesce(32).unwrap();
    engine.pause().unwrap();
    assert_eq!(
        sim.state().playback_state,
        engine.get_state().playback_state
    );

    sim.step(SimStep::Client(SimClientCmd::Resume)).unwrap();
    sim.quiesce(32).unwrap();
    engine.resume().unwrap();
    assert_eq!(
        sim.state().playback_state,
        engine.get_state().playback_state
    );

    // Barrier 3: UpdatePluginChain (Gain 2ch)
    let plugins = vec![PluginConfig::new(
        "gain",
        serde_json::json!({ "gain_db": -3.0, "channels": 2 }),
    )];
    sim.step(SimStep::Client(SimClientCmd::UpdateChain {
        channels: 2,
        sample_rate: 48_000,
    }))
    .unwrap();
    sim.quiesce(32).unwrap();
    engine.update_plugin_chain(&plugins).unwrap();

    let sim_s = sim.state();
    let live_s = engine.get_state();
    assert_eq!(sim_s.num_channels, live_s.num_channels);
    assert_eq!(sim_s.sample_rate, live_s.sample_rate);
    assert_eq!(sim_s.playback_epoch, live_s.playback_epoch);

    // Barrier 4: Shutdown
    sim.step(SimStep::Client(SimClientCmd::Shutdown)).unwrap();
    sim.quiesce(32).unwrap();
    engine.shutdown().unwrap();
    assert_eq!(sim.manager.lifecycle, ManagerLifecycle::Terminated);
}

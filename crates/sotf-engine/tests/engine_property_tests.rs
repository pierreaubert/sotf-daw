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
    ControlState, EngineLifecycle, FsmEvent, StreamSeq, TopologyState, TransportState, step,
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
    plan_dsd_output, plan_engine_features, plan_network_endpoint, plan_output_access, probe_file,
};
use sotf_audio_player_midi::sequencer::{MidiClip, MidiEvent, MidiRegion};

// ============================================================================
// 1. Engine Lifecycle HFSM Property Tests
// ============================================================================

#[derive(Debug, Clone)]
enum GenFsmOp {
    InitSucceeded {
        in_rate: u32,
        out_rate: u32,
        host_ch: usize,
        max_ch: usize,
        vol: f32,
        muted: bool,
    },
    InitFailed,
    Play {
        track: u8,
        pos: f64,
    },
    Pause,
    Resume,
    Stop,
    Seek(f64),
    QueueNext(u8),
    CancelNext,
    SetVolume(f32),
    Mute(bool),
    Bypass(bool),
    TopologyCommitted {
        generation: u64,
        ch: usize,
        rate: u32,
        latency: usize,
    },
    ParameterCommitted {
        ch: usize,
        rate: u32,
        latency: usize,
    },
    DecoderStarted {
        seq_delta: i8,
    },
    DecoderStartFailed {
        seq_delta: i8,
    },
    DecoderEos {
        seq_delta: i8,
    },
    DecoderGapless {
        seq_delta: i8,
        track: u8,
    },
    SeekComplete {
        seq_delta: i8,
    },
    PositionUpdate {
        seq_delta: i8,
        pos: f64,
    },
    PlaybackMeter {
        seq_delta: i8,
        peak: f32,
    },
    PlaybackDrained {
        seq_delta: i8,
        peak: f32,
    },
    PlaybackStopAck {
        seq_delta: i8,
        peak: f32,
    },
    PlaybackReconfigured {
        generation: u64,
        rate: u32,
        ch: usize,
    },
    PlaybackReconfigureFailed,
    WorkerDied {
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

fn fsm_op_strategy() -> impl Strategy<Value = GenFsmOp> {
    prop_oneof![
        1 => (rate_strategy(), rate_strategy(), 1usize..=8, 0usize..=8, 0.0f32..=1.0, any::<bool>())
            .prop_map(|(in_rate, out_rate, host_ch, max_ch, vol, muted)| GenFsmOp::InitSucceeded {
                in_rate,
                out_rate,
                host_ch,
                max_ch,
                vol,
                muted,
            }),
        1 => Just(GenFsmOp::InitFailed),
        3 => (0u8..4, -10.0f64..600.0).prop_map(|(track, pos)| GenFsmOp::Play { track, pos }),
        2 => Just(GenFsmOp::Pause),
        2 => Just(GenFsmOp::Resume),
        2 => Just(GenFsmOp::Stop),
        2 => (-10.0f64..600.0).prop_map(GenFsmOp::Seek),
        2 => (0u8..4).prop_map(GenFsmOp::QueueNext),
        1 => Just(GenFsmOp::CancelNext),
        2 => finite_or_weird_f32().prop_map(GenFsmOp::SetVolume),
        2 => any::<bool>().prop_map(GenFsmOp::Mute),
        2 => any::<bool>().prop_map(GenFsmOp::Bypass),
        2 => (0u64..8, 1usize..=8, rate_strategy(), 0usize..=4096).prop_map(
            |(generation, ch, rate, latency)| GenFsmOp::TopologyCommitted {
                generation,
                ch,
                rate,
                latency,
            }
        ),
        2 => (1usize..=8, rate_strategy(), 0usize..=4096).prop_map(
            |(ch, rate, latency)| GenFsmOp::ParameterCommitted { ch, rate, latency }
        ),
        3 => (-1i8..=1).prop_map(|seq_delta| GenFsmOp::DecoderStarted { seq_delta }),
        1 => (-1i8..=1).prop_map(|seq_delta| GenFsmOp::DecoderStartFailed { seq_delta }),
        2 => (-1i8..=1).prop_map(|seq_delta| GenFsmOp::DecoderEos { seq_delta }),
        2 => (-1i8..=1, 0u8..4).prop_map(|(seq_delta, track)| GenFsmOp::DecoderGapless { seq_delta, track }),
        2 => (-1i8..=1).prop_map(|seq_delta| GenFsmOp::SeekComplete { seq_delta }),
        2 => (-1i8..=1, 0.0f64..600.0).prop_map(|(seq_delta, pos)| GenFsmOp::PositionUpdate { seq_delta, pos }),
        2 => (-1i8..=1, finite_or_weird_f32()).prop_map(|(seq_delta, peak)| GenFsmOp::PlaybackMeter { seq_delta, peak }),
        2 => (-1i8..=1, finite_or_weird_f32()).prop_map(|(seq_delta, peak)| GenFsmOp::PlaybackDrained { seq_delta, peak }),
        2 => (-1i8..=1, finite_or_weird_f32()).prop_map(|(seq_delta, peak)| GenFsmOp::PlaybackStopAck { seq_delta, peak }),
        2 => (0u64..8, rate_strategy(), 1usize..=8).prop_map(
            |(generation, rate, ch)| GenFsmOp::PlaybackReconfigured {
                generation,
                rate,
                ch,
            }
        ),
        1 => Just(GenFsmOp::PlaybackReconfigureFailed),
        1 => prop::option::of(finite_or_weird_f32()).prop_map(|retained_peak| GenFsmOp::WorkerDied { retained_peak }),
        1 => Just(GenFsmOp::Shutdown),
        1 => Just(GenFsmOp::ShutdownComplete),
    ]
}

fn resolve_seq(lifecycle: &EngineLifecycle, delta: i8) -> StreamSeq {
    let base = match lifecycle {
        EngineLifecycle::Running(r) => r.transport.stream_seq().0,
        EngineLifecycle::Poisoned(p) => p.last_stream_seq.0,
        _ => 0,
    };
    let shifted = if delta < 0 {
        base.saturating_sub(u64::from(delta.unsigned_abs()))
    } else {
        base.saturating_add(delta as u64)
    };
    StreamSeq(shifted)
}

fn op_to_event(lifecycle: &EngineLifecycle, op: GenFsmOp) -> FsmEvent {
    let src = |t: u8| AudioSource::File(format!("track_{t}.wav").into());
    match op {
        GenFsmOp::InitSucceeded {
            in_rate,
            out_rate,
            host_ch,
            max_ch,
            vol,
            muted,
        } => FsmEvent::InitSucceeded {
            topology: TopologyState::new(in_rate, out_rate, host_ch, max_ch),
            control: ControlState { volume: vol, muted },
        },
        GenFsmOp::InitFailed => FsmEvent::InitFailed("init failed".to_string()),
        GenFsmOp::Play { track, pos } => FsmEvent::Play {
            source: src(track),
            position: pos,
        },
        GenFsmOp::Pause => FsmEvent::Pause,
        GenFsmOp::Resume => FsmEvent::Resume,
        GenFsmOp::Stop => FsmEvent::Stop,
        GenFsmOp::Seek(p) => FsmEvent::Seek(p),
        GenFsmOp::QueueNext(t) => FsmEvent::QueueNext(src(t)),
        GenFsmOp::CancelNext => FsmEvent::CancelNext,
        GenFsmOp::SetVolume(v) => FsmEvent::SetVolume(v),
        GenFsmOp::Mute(m) => FsmEvent::Mute(m),
        GenFsmOp::Bypass(b) => FsmEvent::BypassProcessing(b),
        GenFsmOp::TopologyCommitted {
            generation,
            ch,
            rate,
            latency,
        } => FsmEvent::TopologyCommitted {
            host_generation: generation,
            output_channels: ch,
            output_sample_rate: rate,
            latency_samples: latency,
        },
        GenFsmOp::ParameterCommitted { ch, rate, latency } => FsmEvent::ParameterCommitted {
            output_channels: ch,
            output_sample_rate: rate,
            latency_samples: latency,
        },
        GenFsmOp::DecoderStarted { seq_delta } => FsmEvent::DecoderStarted {
            seq: resolve_seq(lifecycle, seq_delta),
        },
        GenFsmOp::DecoderStartFailed { seq_delta } => FsmEvent::DecoderStartFailed {
            seq: resolve_seq(lifecycle, seq_delta),
            error: "decode err".to_string(),
        },
        GenFsmOp::DecoderEos { seq_delta } => FsmEvent::DecoderEos {
            seq: resolve_seq(lifecycle, seq_delta),
        },
        GenFsmOp::DecoderGapless { seq_delta, track } => FsmEvent::DecoderGaplessTransition {
            seq: resolve_seq(lifecycle, seq_delta),
            source: src(track),
        },
        GenFsmOp::SeekComplete { seq_delta } => FsmEvent::SeekComplete {
            seq: resolve_seq(lifecycle, seq_delta),
        },
        GenFsmOp::PositionUpdate { seq_delta, pos } => FsmEvent::PositionUpdate {
            seq: resolve_seq(lifecycle, seq_delta),
            position: pos,
        },
        GenFsmOp::PlaybackMeter { seq_delta, peak } => FsmEvent::PlaybackMeter {
            seq: resolve_seq(lifecycle, seq_delta),
            peak_linear: peak,
        },
        GenFsmOp::PlaybackDrained { seq_delta, peak } => FsmEvent::PlaybackDrained {
            seq: resolve_seq(lifecycle, seq_delta),
            epoch_peak_max: peak,
        },
        GenFsmOp::PlaybackStopAck { seq_delta, peak } => FsmEvent::PlaybackStopAck {
            seq: resolve_seq(lifecycle, seq_delta),
            epoch_peak_max: peak,
        },
        GenFsmOp::PlaybackReconfigured {
            generation,
            rate,
            ch,
        } => FsmEvent::PlaybackReconfigured {
            output_generation: generation,
            sample_rate: rate,
            channels: ch,
        },
        GenFsmOp::PlaybackReconfigureFailed => {
            FsmEvent::PlaybackReconfigureFailed("reconfig err".to_string())
        }
        GenFsmOp::WorkerDied { retained_peak } => FsmEvent::WorkerDied {
            worker: "processing",
            reason: "panic".to_string(),
            retained_peak,
        },
        GenFsmOp::Shutdown => FsmEvent::Shutdown { reply_id: Some(1) },
        GenFsmOp::ShutdownComplete => FsmEvent::ShutdownComplete,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // INVARIANT: Arbitrary HFSM event sequences preserve lifecycle monotonicity,
    // absorbing Terminated state, Poisoned confinement, monotonic StreamSeq,
    // and finite latched peak values.
    #[test]
    fn fsm_invariants_hold_under_random_event_sequences(
        ops in prop::collection::vec(fsm_op_strategy(), 1..80),
        start_running in any::<bool>(),
    ) {
        let mut lifecycle = EngineLifecycle::new();
        if start_running {
            let _ = step(
                &mut lifecycle,
                FsmEvent::InitSucceeded {
                    topology: TopologyState::new(48_000, 48_000, 2, 2),
                    control: ControlState::default(),
                },
            );
        }

        let mut max_seq = 0u64;
        for op in ops {
            let was_terminated = matches!(lifecycle, EngineLifecycle::Terminated);
            let was_poisoned = matches!(lifecycle, EngineLifecycle::Poisoned(_));
            let was_shutting_down = matches!(lifecycle, EngineLifecycle::ShuttingDown { .. });

            let event = op_to_event(&lifecycle, op);
            let effects = step(&mut lifecycle, event);

            if was_terminated {
                prop_assert!(matches!(lifecycle, EngineLifecycle::Terminated));
                prop_assert!(effects.is_empty(), "Terminated must emit no effects");
            }
            if was_shutting_down {
                prop_assert!(
                    matches!(
                        lifecycle,
                        EngineLifecycle::ShuttingDown { .. } | EngineLifecycle::Terminated
                    ),
                    "ShuttingDown can only stay ShuttingDown or transition to Terminated"
                );
            }
            if was_poisoned {
                prop_assert!(
                    matches!(
                        lifecycle,
                        EngineLifecycle::Poisoned(_)
                            | EngineLifecycle::ShuttingDown { .. }
                            | EngineLifecycle::Terminated
                    ),
                    "Poisoned can never return to Running or Initializing"
                );
            }

            match &lifecycle {
                EngineLifecycle::Running(r) => {
                    let cur_seq = r.transport.stream_seq().0;
                    prop_assert!(
                        cur_seq >= max_seq,
                        "StreamSeq regressed: {} < {}",
                        cur_seq,
                        max_seq
                    );
                    max_seq = cur_seq;
                    prop_assert!(
                        r.transport.peak_max().is_finite() && r.transport.peak_max() >= 0.0,
                        "Running peak_max must stay finite and non-negative, got {}",
                        r.transport.peak_max()
                    );
                    prop_assert!(
                        r.next_stream_seq.0 >= cur_seq,
                        "next_stream_seq ({}) must be >= active seq ({})",
                        r.next_stream_seq.0,
                        cur_seq
                    );
                }
                EngineLifecycle::Poisoned(p) => {
                    prop_assert!(
                        p.peak_max.is_finite() && p.peak_max >= 0.0,
                        "Poisoned peak_max must stay finite and non-negative, got {}",
                        p.peak_max
                    );
                }
                _ => {}
            }
        }
    }

    // INVARIANT: Stale worker events (seq < active_seq) never mutate TransportState.
    #[test]
    fn fsm_fences_out_stale_worker_events(
        num_plays in 2usize..6,
        stale_peak in 0.0f32..10.0,
        stale_pos in 0.0f64..100.0,
    ) {
        let mut lifecycle = EngineLifecycle::new();
        step(
            &mut lifecycle,
            FsmEvent::InitSucceeded {
                topology: TopologyState::new(48_000, 48_000, 2, 2),
                control: ControlState::default(),
            },
        );
        for i in 0..num_plays {
            step(
                &mut lifecycle,
                FsmEvent::Play {
                    source: AudioSource::File(format!("t{i}.wav").into()),
                    position: 0.0,
                },
            );
        }
        let active_seq = match &lifecycle {
            EngineLifecycle::Running(r) => r.transport.stream_seq(),
            _ => unreachable!(),
        };
        step(&mut lifecycle, FsmEvent::DecoderStarted { seq: active_seq });
        let snapshot = lifecycle.clone();

        let stale_seq = StreamSeq(active_seq.0 - 1);
        for stale in [
            FsmEvent::DecoderStarted { seq: stale_seq },
            FsmEvent::DecoderStartFailed {
                seq: stale_seq,
                error: "stale".into(),
            },
            FsmEvent::DecoderEos { seq: stale_seq },
            FsmEvent::SeekComplete { seq: stale_seq },
            FsmEvent::PositionUpdate {
                seq: stale_seq,
                position: stale_pos,
            },
            FsmEvent::PlaybackMeter {
                seq: stale_seq,
                peak_linear: stale_peak,
            },
            FsmEvent::PlaybackDrained {
                seq: stale_seq,
                epoch_peak_max: stale_peak,
            },
            FsmEvent::PlaybackStopAck {
                seq: stale_seq,
                epoch_peak_max: stale_peak,
            },
        ] {
            let effects = step(&mut lifecycle, stale);
            prop_assert!(effects.is_empty());
            prop_assert_eq!(&lifecycle, &snapshot);
        }

        // Active transport must still be Playing with unchanged stream_seq.
        if let EngineLifecycle::Running(r) = &lifecycle {
            let is_playing = matches!(r.transport, TransportState::Playing { .. });
            prop_assert!(is_playing);
        }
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

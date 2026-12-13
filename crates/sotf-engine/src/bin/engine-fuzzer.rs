//! Deterministic multi-target fuzzer for `sotf-engine`.
//!
//! Exercises six core engine subsystems under randomized, mutated, and adversarial inputs:
//! - `fsm`: pure `EngineLifecycle` HFSM event sequences
//! - `decoders`: mutated WAV/DSF/DFF headers and arbitrary byte streams (`probe_file`,
//!   `create_decoder`, `DsfPcmDecoder`, `DffPcmDecoder`, `analyze_waveform`, `analyze_file_limited`)
//! - `timeline`: multi-track audio + MIDI `Timeline`, `Clip`, `Transport`, and `TimelineProcessor`
//! - `embedded`: `EmbeddedAudioEngine` with randomized plugin chains, waveforms, and automation
//! - `plugins`: `PluginChain`, `PluginGraphConfig`, `EngineConfig`, matrix presets/resize
//! - `project`: `Project` save/load round-trips, path resolution, and corrupted JSON resilience

use clap::{Parser, ValueEnum};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde_json::json;
use sotf_audio::decoder::dsd::{DffPcmDecoder, DsfPcmDecoder};
use sotf_audio::engine::fsm::{
    ControlState, EngineLifecycle, FsmEvent, StreamSeq, TopologyState, step,
};
use sotf_audio::plugins::{
    PluginChain, PluginType, apply_matrix_preset, available_matrix_presets, detect_matrix_preset,
    resize_matrix,
};
use sotf_audio::project::{Project, TrackConfig};
use sotf_audio::replaygain::analyze_file_limited;
use sotf_audio::timeline::{
    Clip, FadeCurve, MidiTrack, Region, TestSynth, Timeline, TimelineProcessor, Track,
};
use sotf_audio::waveform::analyze_waveform;
use sotf_audio::{
    AudioDecoder, AudioSource, EmbeddedAudioEngine, EngineConfig, PluginConfig, PluginGraphConfig,
    PluginGraphEdgeConfig, PluginGraphNodeConfig, create_decoder, probe_file,
};
use sotf_audio_player_midi::sequencer::{MidiClip, MidiEvent, MidiRegion};
use sotf_plugins::ParameterValue;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum FuzzTarget {
    All,
    Fsm,
    Decoders,
    Timeline,
    Embedded,
    Plugins,
    Project,
}

#[derive(Debug, Parser)]
#[command(
    name = "engine-fuzzer",
    about = "Deterministic multi-target fuzzer for sotf-engine"
)]
struct Args {
    /// Deterministic PRNG seed
    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// Number of fuzz cases per target
    #[arg(long, default_value_t = 250)]
    cases: usize,

    /// Subsystem target to fuzz
    #[arg(long, value_enum, default_value_t = FuzzTarget::All)]
    target: FuzzTarget,

    /// Print detailed per-target statistics
    #[arg(long, default_value_t = false)]
    verbose: bool,
}

#[derive(Default, Debug)]
struct TargetStats {
    name: &'static str,
    cases: usize,
    ops: usize,
    decoded_frames: usize,
}

fn main() {
    let args = Args::parse();
    match run_selected(args.target, args.seed, args.cases, args.verbose) {
        Ok(stats) => {
            let total_cases: usize = stats.iter().map(|s| s.cases).sum();
            let total_ops: usize = stats.iter().map(|s| s.ops).sum();
            println!(
                "engine-fuzzer ok: seed={}, targets={}, total_cases={}, total_ops={}",
                args.seed,
                stats.len(),
                total_cases,
                total_ops
            );
            if args.verbose {
                for s in &stats {
                    println!(
                        "  - {:10}: cases={}, ops={}, decoded_frames={}",
                        s.name, s.cases, s.ops, s.decoded_frames
                    );
                }
            }
        }
        Err(err) => {
            eprintln!("engine-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

fn run_selected(
    target: FuzzTarget,
    seed: u64,
    cases: usize,
    verbose: bool,
) -> Result<Vec<TargetStats>, String> {
    let targets: &[FuzzTarget] = match target {
        FuzzTarget::All => &[
            FuzzTarget::Fsm,
            FuzzTarget::Decoders,
            FuzzTarget::Timeline,
            FuzzTarget::Embedded,
            FuzzTarget::Plugins,
            FuzzTarget::Project,
        ],
        single => std::slice::from_ref(match single {
            FuzzTarget::Fsm => &FuzzTarget::Fsm,
            FuzzTarget::Decoders => &FuzzTarget::Decoders,
            FuzzTarget::Timeline => &FuzzTarget::Timeline,
            FuzzTarget::Embedded => &FuzzTarget::Embedded,
            FuzzTarget::Plugins => &FuzzTarget::Plugins,
            FuzzTarget::Project => &FuzzTarget::Project,
            FuzzTarget::All => unreachable!(),
        }),
    };

    let mut all_stats = Vec::with_capacity(targets.len());
    for (idx, &t) in targets.iter().enumerate() {
        let derived_seed = seed.wrapping_add((idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let stat = match t {
            FuzzTarget::Fsm => fuzz_fsm(derived_seed, cases)?,
            FuzzTarget::Decoders => fuzz_decoders(derived_seed, cases)?,
            FuzzTarget::Timeline => fuzz_timeline(derived_seed, cases)?,
            FuzzTarget::Embedded => fuzz_embedded(derived_seed, cases)?,
            FuzzTarget::Plugins => fuzz_plugins(derived_seed, cases)?,
            FuzzTarget::Project => fuzz_project(derived_seed, cases)?,
            FuzzTarget::All => unreachable!(),
        };
        if verbose {
            eprintln!(
                "[engine-fuzzer] {} passed ({} cases, {} ops)",
                stat.name, stat.cases, stat.ops
            );
        }
        all_stats.push(stat);
    }
    Ok(all_stats)
}

fn run_guarded<F>(target: &str, seed: u64, case_idx: usize, f: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => Err(format!(
            "target={target} seed={seed} case={case_idx}: invariant failed: {msg}"
        )),
        Err(payload) => {
            let panic_msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic>".to_string());
            Err(format!(
                "target={target} seed={seed} case={case_idx}: PANIC: {panic_msg}"
            ))
        }
    }
}

// ============================================================================
// Target 1: Pure Engine HFSM Fuzzer
// ============================================================================

fn random_weird_f32(rng: &mut StdRng) -> f32 {
    match rng.random_range(0..10) {
        0 => f32::NAN,
        1 => f32::INFINITY,
        2 => f32::NEG_INFINITY,
        3 => -0.0,
        4 => 0.0,
        _ => rng.random_range(-2.0f32..4.0),
    }
}

fn random_rate(rng: &mut StdRng) -> u32 {
    const RATES: [u32; 5] = [44_100, 48_000, 88_200, 96_000, 192_000];
    RATES[rng.random_range(0..RATES.len())]
}

fn fuzz_fsm(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut stats = TargetStats {
        name: "fsm",
        ..Default::default()
    };

    for case_idx in 0..cases {
        let case_seed: u64 = rng.random();
        let mut ops_done = 0usize;
        run_guarded("fsm", seed, case_idx, || {
            let mut crng = StdRng::seed_from_u64(case_seed);
            let mut lifecycle = EngineLifecycle::new();
            if crng.random_bool(0.85) {
                let in_rate = random_rate(&mut crng);
                let out_rate = random_rate(&mut crng);
                let host_ch = crng.random_range(1..=8);
                let max_ch = crng.random_range(0..=8);
                let _ = step(
                    &mut lifecycle,
                    FsmEvent::InitSucceeded {
                        topology: TopologyState::new(in_rate, out_rate, host_ch, max_ch),
                        control: ControlState::default(),
                    },
                );
            }

            let mut max_seq = 0u64;
            let num_steps = crng.random_range(32..=150);
            for _ in 0..num_steps {
                let was_terminated = matches!(lifecycle, EngineLifecycle::Terminated);
                let was_poisoned = matches!(lifecycle, EngineLifecycle::Poisoned(_));
                let was_shutting_down = matches!(lifecycle, EngineLifecycle::ShuttingDown { .. });

                let cur_seq = match &lifecycle {
                    EngineLifecycle::Running(r) => r.transport.stream_seq().0,
                    EngineLifecycle::Poisoned(p) => p.last_stream_seq.0,
                    _ => 0,
                };
                let pick_seq = |r: &mut StdRng| -> StreamSeq {
                    match r.random_range(0..4) {
                        0 => StreamSeq(cur_seq.saturating_sub(1)),
                        1 | 2 => StreamSeq(cur_seq),
                        _ => StreamSeq(cur_seq.saturating_add(1)),
                    }
                };
                let src = |r: &mut StdRng| {
                    AudioSource::File(format!("t{}.wav", r.random_range(0..4)).into())
                };

                let event = match crng.random_range(0..27) {
                    0 => FsmEvent::InitSucceeded {
                        topology: TopologyState::new(48_000, 48_000, 2, 2),
                        control: ControlState::default(),
                    },
                    1 => FsmEvent::InitFailed("init failed".into()),
                    2 | 3 => FsmEvent::Play {
                        source: src(&mut crng),
                        position: crng.random_range(-5.0..120.0),
                    },
                    4 => FsmEvent::Pause,
                    5 => FsmEvent::Resume,
                    6 => FsmEvent::Stop,
                    7 => FsmEvent::Seek(crng.random_range(-5.0..120.0)),
                    8 => FsmEvent::QueueNext(src(&mut crng)),
                    9 => FsmEvent::CancelNext,
                    10 => FsmEvent::SetVolume(random_weird_f32(&mut crng)),
                    11 => FsmEvent::Mute(crng.random_bool(0.5)),
                    12 => FsmEvent::BypassProcessing(crng.random_bool(0.5)),
                    13 => FsmEvent::TopologyCommitted {
                        host_generation: crng.random_range(0..16),
                        output_channels: crng.random_range(1..=8),
                        output_sample_rate: random_rate(&mut crng),
                        latency_samples: crng.random_range(0..=4096),
                    },
                    14 => FsmEvent::ParameterCommitted {
                        output_channels: crng.random_range(1..=8),
                        output_sample_rate: random_rate(&mut crng),
                        latency_samples: crng.random_range(0..=4096),
                    },
                    15 => FsmEvent::DecoderStarted {
                        seq: pick_seq(&mut crng),
                    },
                    16 => FsmEvent::DecoderStartFailed {
                        seq: pick_seq(&mut crng),
                        error: "err".into(),
                    },
                    17 => FsmEvent::DecoderEos {
                        seq: pick_seq(&mut crng),
                    },
                    18 => FsmEvent::DecoderGaplessTransition {
                        seq: pick_seq(&mut crng),
                        source: src(&mut crng),
                    },
                    19 => FsmEvent::SeekComplete {
                        seq: pick_seq(&mut crng),
                    },
                    20 => FsmEvent::PositionUpdate {
                        seq: pick_seq(&mut crng),
                        position: crng.random_range(0.0..500.0),
                    },
                    21 => FsmEvent::PlaybackMeter {
                        seq: pick_seq(&mut crng),
                        peak_linear: random_weird_f32(&mut crng),
                    },
                    22 => FsmEvent::PlaybackDrained {
                        seq: pick_seq(&mut crng),
                        epoch_peak_max: random_weird_f32(&mut crng),
                    },
                    23 => FsmEvent::PlaybackStopAck {
                        seq: pick_seq(&mut crng),
                        epoch_peak_max: random_weird_f32(&mut crng),
                    },
                    24 => FsmEvent::PlaybackReconfigured {
                        output_generation: crng.random_range(0..16),
                        sample_rate: random_rate(&mut crng),
                        channels: crng.random_range(1..=8),
                    },
                    25 => {
                        if crng.random_bool(0.1) {
                            FsmEvent::WorkerDied {
                                worker: "decoder",
                                reason: "boom".into(),
                                retained_peak: Some(random_weird_f32(&mut crng)),
                            }
                        } else {
                            FsmEvent::PlaybackReconfigureFailed("reconf".into())
                        }
                    }
                    _ => {
                        if crng.random_bool(0.15) {
                            FsmEvent::Shutdown { reply_id: Some(7) }
                        } else {
                            FsmEvent::ShutdownComplete
                        }
                    }
                };

                let effects = step(&mut lifecycle, event);
                ops_done += 1;

                if was_terminated
                    && (!matches!(lifecycle, EngineLifecycle::Terminated) || !effects.is_empty())
                {
                    return Err("Terminated state was not absorbing".into());
                }
                if was_shutting_down
                    && !matches!(
                        lifecycle,
                        EngineLifecycle::ShuttingDown { .. } | EngineLifecycle::Terminated
                    )
                {
                    return Err("ShuttingDown transitioned to invalid state".into());
                }
                if was_poisoned
                    && matches!(
                        lifecycle,
                        EngineLifecycle::Initializing | EngineLifecycle::Running(_)
                    )
                {
                    return Err("Poisoned escaped back to Running/Initializing".into());
                }

                match &lifecycle {
                    EngineLifecycle::Running(r) => {
                        let seq = r.transport.stream_seq().0;
                        if seq < max_seq {
                            return Err(format!("StreamSeq regressed: {seq} < {max_seq}"));
                        }
                        max_seq = seq;
                        if !r.transport.peak_max().is_finite() || r.transport.peak_max() < 0.0 {
                            return Err(format!(
                                "invalid Running peak_max: {}",
                                r.transport.peak_max()
                            ));
                        }
                        if r.next_stream_seq.0 < seq {
                            return Err(format!(
                                "next_stream_seq {} < active seq {seq}",
                                r.next_stream_seq.0
                            ));
                        }
                    }
                    EngineLifecycle::Poisoned(p)
                        if !p.peak_max.is_finite() || p.peak_max < 0.0 =>
                    {
                        return Err(format!("invalid Poisoned peak_max: {}", p.peak_max));
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
        stats.cases += 1;
        stats.ops += ops_done;
    }

    Ok(stats)
}

// ============================================================================
// Target 2: Decoder & Binary Container Fuzzer (WAV / DSF / DFF / Random)
// ============================================================================

fn build_wav_bytes(sample_rate: u32, channels: u16, frames: usize, rng: &mut StdRng) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
        for _ in 0..frames * usize::from(channels) {
            let s: i16 = rng.random_range(-20_000..=20_000);
            writer.write_sample(s).unwrap();
        }
        writer.finalize().unwrap();
    }
    cursor.into_inner()
}

fn dsf_chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + payload.len());
    bytes.extend_from_slice(&id);
    bytes.extend_from_slice(&(12u64 + payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn build_dsf_bytes(channels: u32, block_size: u32, payload: &[u8]) -> Vec<u8> {
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u32.to_le_bytes());
    fmt.extend_from_slice(&0u32.to_le_bytes());
    fmt.extend_from_slice(&2u32.to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&2_822_400u32.to_le_bytes());
    fmt.extend_from_slice(&1u32.to_le_bytes());
    let sample_count = (payload.len() as u64 / u64::from(channels.max(1))) * 8;
    fmt.extend_from_slice(&sample_count.to_le_bytes());
    fmt.extend_from_slice(&block_size.to_le_bytes());
    fmt.extend_from_slice(&0u32.to_le_bytes());

    let fmt_chunk = dsf_chunk(*b"fmt ", &fmt);
    let data_chunk = dsf_chunk(*b"data", payload);
    let file_size = 28u64 + fmt_chunk.len() as u64 + data_chunk.len() as u64;

    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"DSD ");
    bytes.extend_from_slice(&28u64.to_le_bytes());
    bytes.extend_from_slice(&file_size.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&fmt_chunk);
    bytes.extend_from_slice(&data_chunk);
    bytes
}

fn dff_chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + payload.len() + (payload.len() & 1));
    bytes.extend_from_slice(&id);
    bytes.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    bytes.extend_from_slice(payload);
    if !payload.len().is_multiple_of(2) {
        bytes.push(0);
    }
    bytes
}

fn build_dff_bytes(channels: u16, payload: &[u8]) -> Vec<u8> {
    let fs = dff_chunk(*b"FS  ", &2_822_400u32.to_be_bytes());
    let mut chnl = Vec::new();
    chnl.extend_from_slice(&channels.to_be_bytes());
    for c in 0..channels {
        let id = match c {
            0 => *b"SLFT",
            1 => *b"SRGT",
            _ => *b"C___",
        };
        chnl.extend_from_slice(&id);
    }
    let chnl = dff_chunk(*b"CHNL", &chnl);
    let cmpr = dff_chunk(*b"CMPR", b"DSD \0");
    let mut prop_payload = Vec::new();
    prop_payload.extend_from_slice(b"SND ");
    prop_payload.extend_from_slice(&fs);
    prop_payload.extend_from_slice(&chnl);
    prop_payload.extend_from_slice(&cmpr);
    let prop = dff_chunk(*b"PROP", &prop_payload);
    let dsd = dff_chunk(*b"DSD ", payload);

    let mut frm8_payload = Vec::new();
    frm8_payload.extend_from_slice(b"DSD ");
    frm8_payload.extend_from_slice(&prop);
    frm8_payload.extend_from_slice(&dsd);
    dff_chunk(*b"FRM8", &frm8_payload)
}

fn mutate_bytes(bytes: &mut Vec<u8>, rng: &mut StdRng) {
    let mutations = rng.random_range(1..=6);
    for _ in 0..mutations {
        match rng.random_range(0..4) {
            0 if !bytes.is_empty() => {
                // Bit flip
                let idx = rng.random_range(0..bytes.len());
                let bit = 1u8 << rng.random_range(0..8);
                bytes[idx] ^= bit;
            }
            1 if !bytes.is_empty() => {
                // Overwrite 1..4 bytes with extreme values
                let idx = rng.random_range(0..bytes.len());
                let val: u8 = match rng.random_range(0..4) {
                    0 => 0x00,
                    1 => 0xFF,
                    2 => 0x7F,
                    _ => rng.random(),
                };
                bytes[idx] = val;
            }
            2 if bytes.len() > 4 => {
                // Truncate
                let new_len = rng.random_range(0..bytes.len());
                bytes.truncate(new_len);
            }
            _ => {
                // Append garbage
                let extra = rng.random_range(1..=16);
                for _ in 0..extra {
                    bytes.push(rng.random());
                }
            }
        }
    }
}

fn drain_decoder_bounded(dec: &mut dyn AudioDecoder, max_chunks: usize) -> Result<usize, String> {
    let mut frames = 0usize;
    let channels = usize::from(dec.spec().channels);
    for _ in 0..max_chunks {
        match dec.decode_next() {
            Ok(Some(decoded)) => {
                if !decoded.samples.iter().all(|s| s.is_finite()) {
                    return Err("decoder emitted non-finite PCM sample".into());
                }
                if channels > 0 && !decoded.samples.len().is_multiple_of(channels) {
                    return Err(format!(
                        "decoded sample count {} not divisible by channels {channels}",
                        decoded.samples.len()
                    ));
                }
                frames += decoded.frame_count();
            }
            Ok(None) | Err(_) => break,
        }
    }
    Ok(frames)
}

fn fuzz_decoders(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let mut stats = TargetStats {
        name: "decoders",
        ..Default::default()
    };

    for case_idx in 0..cases {
        let mode = case_idx % 4;
        let (ext, mut data) = match mode {
            0 => {
                let sr = [22_050u32, 44_100, 48_000][rng.random_range(0..3)];
                let ch = rng.random_range(1u16..=4);
                let frames = rng.random_range(16..=256);
                let mut b = build_wav_bytes(sr, ch, frames, &mut rng);
                if rng.random_bool(0.7) {
                    mutate_bytes(&mut b, &mut rng);
                }
                ("wav", b)
            }
            1 => {
                let ch = rng.random_range(1u32..=2);
                let block = [64u32, 256, 4096][rng.random_range(0..3)];
                let payload = vec![0x69u8; (ch * block) as usize];
                let mut b = build_dsf_bytes(ch, block, &payload);
                if rng.random_bool(0.75) {
                    mutate_bytes(&mut b, &mut rng);
                }
                ("dsf", b)
            }
            2 => {
                let ch = rng.random_range(1u16..=2);
                let payload = vec![0x69u8; usize::from(ch) * 128];
                let mut b = build_dff_bytes(ch, &payload);
                if rng.random_bool(0.75) {
                    mutate_bytes(&mut b, &mut rng);
                }
                ("dff", b)
            }
            _ => {
                let exts = ["wav", "dsf", "dff", "flac", "mp3", "ogg"];
                let ext = exts[rng.random_range(0..exts.len())];
                let len = rng.random_range(0..=512);
                let mut b = vec![0u8; len];
                rng.fill(&mut b[..]);
                (ext, b)
            }
        };

        let path = tmp.path().join(format!("case_{case_idx}.{ext}"));
        std::fs::write(&path, &data).map_err(|e| format!("write: {e}"))?;
        let seek_target = rng.random_range(0u64..=512);
        let mut decoded_here = 0usize;

        run_guarded("decoders", seed, case_idx, || {
            let _ = probe_file(&path);
            match ext {
                "dsf" => {
                    if let Ok(mut dec) = DsfPcmDecoder::new(&path) {
                        decoded_here += drain_decoder_bounded(&mut dec, 8)?;
                        let _ = dec.seek(seek_target);
                        decoded_here += drain_decoder_bounded(&mut dec, 4)?;
                    }
                }
                "dff" => {
                    if let Ok(mut dec) = DffPcmDecoder::new(&path) {
                        decoded_here += drain_decoder_bounded(&mut dec, 8)?;
                        let _ = dec.seek(seek_target);
                        decoded_here += drain_decoder_bounded(&mut dec, 4)?;
                    }
                }
                _ => {
                    if let Ok(mut dec) = create_decoder(&path) {
                        decoded_here += drain_decoder_bounded(dec.as_mut(), 8)?;
                        let _ = dec.seek(seek_target);
                        decoded_here += drain_decoder_bounded(dec.as_mut(), 4)?;
                    }
                    if ext == "wav" {
                        let _ = analyze_waveform(&path);
                        let _ = analyze_file_limited(&path, Some(4096));
                    }
                }
            }
            // Drop data usage explicitly so clippy doesn't flag mutability if unmutated
            data.clear();
            Ok(())
        })?;

        let _ = std::fs::remove_file(&path);
        stats.cases += 1;
        stats.ops += 3;
        stats.decoded_frames += decoded_here;
    }

    Ok(stats)
}

// ============================================================================
// Target 3: Multi-Track Timeline & TimelineProcessor Fuzzer
// ============================================================================

fn write_temp_wav(path: &Path, sr: u32, ch: u16, frames: usize, rng: &mut StdRng) {
    let bytes = build_wav_bytes(sr, ch, frames, rng);
    std::fs::write(path, bytes).unwrap();
}

fn fuzz_timeline(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let wav_mono = tmp.path().join("mono.wav");
    let wav_stereo = tmp.path().join("stereo.wav");
    write_temp_wav(&wav_mono, 48_000, 1, 512, &mut rng);
    write_temp_wav(&wav_stereo, 48_000, 2, 512, &mut rng);

    let mut stats = TargetStats {
        name: "timeline",
        ..Default::default()
    };

    for case_idx in 0..cases {
        let case_seed: u64 = rng.random();
        let mut ops_done = 0usize;
        run_guarded("timeline", seed, case_idx, || {
            let mut crng = StdRng::seed_from_u64(case_seed);
            let sr = 48_000u32;
            let out_ch = [1usize, 2, 4][crng.random_range(0..3)];
            let frame_size = [32usize, 64, 128][crng.random_range(0..3)];
            let mut tl = Timeline::new(out_ch, sr, frame_size);

            // 0..=2 audio tracks
            let num_audio = crng.random_range(0..=2);
            for t in 0..num_audio {
                let ch = [1usize, 2][crng.random_range(0..2)];
                let wav_path = if ch == 1 { &wav_mono } else { &wav_stereo };
                let mut track = Track::new(format!("audio_{t}"), ch, sr);
                track.volume = crng.random_range(0.0f32..=1.2);
                track.pan = crng.random_range(-1.0f32..=1.0);
                track.muted = crng.random_bool(0.2);
                track.solo = crng.random_bool(0.15);

                let num_regions = crng.random_range(0..=3);
                for _ in 0..num_regions {
                    let source_offset = crng.random_range(0u64..=256);
                    let max_dur = 512u64.saturating_sub(source_offset);
                    let dur = crng.random_range(0u64..=max_dur);
                    let mut clip = Clip::from_file(wav_path, dur);
                    clip.source_offset_samples = source_offset;
                    clip.gain_db = crng.random_range(-24.0f32..=6.0);
                    clip.fade_in_samples = crng.random_range(0u64..=256);
                    clip.fade_out_samples = crng.random_range(0u64..=256);
                    clip.fade_curve = match crng.random_range(0..3) {
                        0 => FadeCurve::Linear,
                        1 => FadeCurve::EqualPower,
                        _ => FadeCurve::SCurve,
                    };
                    clip.time_stretch_ratio = [0.5f64, 1.0, 2.0][crng.random_range(0..3)];
                    clip.reverse = crng.random_bool(0.25);
                    let pos = crng.random_range(0u64..=256);
                    track.add_region(Region::new(clip, pos));
                }
                tl.add_track(track);
            }

            // 0..=2 MIDI tracks
            let num_midi = crng.random_range(0..=2);
            for m in 0..num_midi {
                let ch = [1usize, 2][crng.random_range(0..2)];
                let mut mtrack = MidiTrack::new(
                    format!("midi_{m}"),
                    Box::new(TestSynth::new(ch, sr)),
                    sr,
                );
                mtrack.volume = crng.random_range(0.0f32..=1.2);
                mtrack.pan = crng.random_range(-1.0f32..=1.0);
                mtrack.muted = crng.random_bool(0.2);
                mtrack.solo = crng.random_bool(0.15);

                let dur = crng.random_range(32u64..=256);
                let mut clip = MidiClip::new(dur);
                let n_events = crng.random_range(1..=6);
                for _ in 0..n_events {
                    let t_ev = crng.random_range(0..dur);
                    let note = crng.random_range(36u8..=84);
                    if crng.random_bool(0.6) {
                        clip.add_event(MidiEvent::note_on(t_ev, 0, note, crng.random_range(1..=127)));
                    } else {
                        clip.add_event(MidiEvent::note_off(t_ev, 0, note));
                    }
                }
                clip.sort();
                let pos = crng.random_range(0u64..=128);
                mtrack.add_region(MidiRegion::new(clip, pos));
                tl.add_midi_track(mtrack);
            }

            tl.build()?;
            let mut proc = TimelineProcessor::new(tl);

            // Random transport ops + render_all (must always terminate cleanly)
            if crng.random_bool(0.5) {
                let rendered = proc.render_all()?;
                ops_done += 1;
                if !rendered.len().is_multiple_of(out_ch) {
                    return Err(format!(
                        "rendered samples {} not a multiple of out_ch {out_ch}",
                        rendered.len()
                    ));
                }
                if !rendered.iter().all(|s| s.is_finite()) {
                    return Err("TimelineProcessor::render_all produced non-finite sample".into());
                }
            } else {
                proc.timeline.transport.play();
                if crng.random_bool(0.4) {
                    let a = crng.random_range(0u64..=128);
                    let b = a + crng.random_range(32u64..=256);
                    proc.timeline.transport.set_loop(Some((a, b)));
                }
                let mut buf = vec![0.0f32; frame_size * out_ch];
                for _ in 0..16 {
                    let frames = proc.timeline.process(&mut buf)?;
                    ops_done += 1;
                    if !buf[..frames * out_ch].iter().all(|s| s.is_finite()) {
                        return Err("Timeline::process produced non-finite sample".into());
                    }
                    if crng.random_bool(0.2) {
                        proc.timeline.seek(crng.random_range(0u64..=256));
                    }
                }
            }
            Ok(())
        })?;
        stats.cases += 1;
        stats.ops += ops_done;
    }

    Ok(stats)
}

// ============================================================================
// Target 4: EmbeddedAudioEngine Fuzzer
// ============================================================================

fn random_plugin_config(channels: usize, rng: &mut StdRng) -> PluginConfig {
    match rng.random_range(0..9) {
        0 => PluginConfig::new("gain", json!({ "gain_db": rng.random_range(-24.0..=12.0) })),
        1 => PluginConfig::new(
            "eq",
            json!({
                "filters": [{
                    "filter_type": "peak",
                    "freq": rng.random_range(80.0..=8000.0),
                    "q": rng.random_range(0.5..=4.0),
                    "db_gain": rng.random_range(-12.0..=12.0)
                }]
            }),
        ),
        2 => PluginConfig::new(
            "compressor",
            json!({
                "threshold_db": rng.random_range(-36.0..=-3.0),
                "ratio": rng.random_range(1.5..=8.0),
                "attack_ms": rng.random_range(1.0..=50.0),
                "release_ms": rng.random_range(20.0..=250.0)
            }),
        ),
        3 => PluginConfig::new(
            "limiter",
            json!({
                "threshold_db": rng.random_range(-12.0..=-0.1),
                "release_ms": rng.random_range(10.0..=200.0)
            }),
        ),
        4 => PluginConfig::new(
            "gate",
            json!({
                "threshold_db": rng.random_range(-60.0..=-10.0),
                "ratio": rng.random_range(2.0..=10.0)
            }),
        ),
        5 => PluginConfig::new(
            "delay",
            json!({
                "delay_ms": rng.random_range(0.5..=40.0),
                "feedback": rng.random_range(0.0..=0.5),
                "mix": rng.random_range(0.0..=1.0)
            }),
        ),
        6 => {
            let mut m = vec![0.0f32; channels * channels];
            apply_matrix_preset(channels, channels, &mut m, "Identity");
            PluginConfig::new(
                "matrix",
                json!({
                    "input_channels": channels,
                    "output_channels": channels,
                    "matrix": m
                }),
            )
        }
        7 => PluginConfig::new("dither", json!({ "bit_depth": 16, "enabled": true })),
        _ => PluginConfig::new("channel_mute_solo", json!({ "enabled": true })),
    }
}

fn fill_waveform(buf: &mut [f32], kind: u8, rng: &mut StdRng) {
    match kind {
        0 => buf.fill(0.0),
        1 => buf.fill(rng.random_range(-0.9..=0.9)),
        2 => {
            buf.fill(0.0);
            if !buf.is_empty() {
                buf[0] = 1.0;
            }
        }
        3 => {
            for s in buf.iter_mut() {
                *s = 1e-38; // denormal stress
            }
        }
        _ => {
            for s in buf.iter_mut() {
                *s = rng.random_range(-1.0f32..=1.0);
            }
        }
    }
}

fn fuzz_embedded(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut stats = TargetStats {
        name: "embedded",
        ..Default::default()
    };

    for case_idx in 0..cases {
        let case_seed: u64 = rng.random();
        let mut ops_done = 0usize;
        run_guarded("embedded", seed, case_idx, || {
            let mut crng = StdRng::seed_from_u64(case_seed);
            let channels = [1usize, 2, 4][crng.random_range(0..3)];
            let sr = [44_100u32, 48_000][crng.random_range(0..2)];
            let max_frames = [64usize, 128, 256][crng.random_range(0..3)];
            let n_plugins = crng.random_range(1..=4);
            let plugins: Vec<PluginConfig> = (0..n_plugins)
                .map(|_| random_plugin_config(channels, &mut crng))
                .collect();

            let cfg = EngineConfig {
                frame_size: max_frames,
                output_sample_rate: sr,
                input_channels: channels,
                output_channels: channels,
                plugins,
                ..Default::default()
            };

            let (mut engine, _diags) =
                EmbeddedAudioEngine::new(&cfg).map_err(|e| format!("build failed: {e:?}"))?;

            let mut pos = crng.random_range(0u64..=10_000);
            let blocks = crng.random_range(2..=8);
            for _ in 0..blocks {
                let nf = crng.random_range(1..=max_frames);
                let mut input = vec![0.0f32; nf * channels];
                fill_waveform(&mut input, crng.random_range(0..6), &mut crng);
                let mut output = vec![0.0f32; nf * channels];

                // Randomly attempt parameter automation on plugin 0 (errors are fine if param doesn't exist)
                if crng.random_bool(0.35) {
                    let _ = engine.set_plugin_parameter_at(
                        0,
                        "gain_db",
                        ParameterValue::Float(crng.random_range(-18.0..=6.0)),
                        crng.random_range(0..nf),
                    );
                }

                let rendered = engine.process_at(pos, &input, &mut output)?;
                ops_done += 1;
                if rendered != nf {
                    return Err(format!("expected {nf} frames, got {rendered}"));
                }
                if !output.iter().all(|s| s.is_finite()) {
                    return Err("EmbeddedAudioEngine produced non-finite output".into());
                }
                if crng.random_bool(0.2) {
                    pos = crng.random_range(0u64..=100_000);
                } else {
                    pos = pos.saturating_add(nf as u64);
                }
            }
            Ok(())
        })?;
        stats.cases += 1;
        stats.ops += ops_done;
    }

    Ok(stats)
}

// ============================================================================
// Target 5: PluginChain, Graph, Config & Matrix Fuzzer
// ============================================================================

fn fuzz_plugins(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut stats = TargetStats {
        name: "plugins",
        ..Default::default()
    };

    const TYPES: [PluginType; 10] = [
        PluginType::Gain,
        PluginType::EQ,
        PluginType::Compressor,
        PluginType::Limiter,
        PluginType::Gate,
        PluginType::Delay,
        PluginType::Matrix,
        PluginType::ChannelMuteSolo,
        PluginType::Dither,
        PluginType::Upmixer,
    ];

    for case_idx in 0..cases {
        let case_seed: u64 = rng.random();
        let mut ops_done = 0usize;
        run_guarded("plugins", seed, case_idx, || {
            let mut crng = StdRng::seed_from_u64(case_seed);

            // 1. PluginChain random edit sequence
            let mut chain = PluginChain::new();
            chain.set_input_channels(crng.random_range(1..=6));
            for _ in 0..crng.random_range(4..=16) {
                match crng.random_range(0..7) {
                    0 | 1 => {
                        let ty = &TYPES[crng.random_range(0..TYPES.len())];
                        let _ = chain.add_plugin(ty);
                    }
                    2 if !chain.is_empty() => {
                        let idx = crng.random_range(0..chain.len());
                        chain.toggle_plugin(idx);
                    }
                    3 if chain.len() >= 2 => {
                        let a = crng.random_range(0..chain.len());
                        let b = crng.random_range(0..chain.len());
                        chain.move_plugin(a, b);
                    }
                    4 if !chain.is_empty() => {
                        let idx = crng.random_range(0..chain.len());
                        if chain.can_remove_plugin(idx) {
                            let _ = chain.remove_plugin(idx);
                        }
                    }
                    5 => {
                        let ch = crng.random_range(1..=8);
                        chain.adapt_matrix_to_input(ch);
                        chain.update_channel_dependent_plugins_for_input(ch);
                    }
                    _ => {
                        let _ = chain.find_channel_conflicts(crng.random_range(1..=6));
                    }
                }
                ops_done += 1;
            }
            let _ = chain.to_plugin_configs(48_000.0);
            let _ = chain.output_channels();

            // 2. Random PluginGraphConfig validation + serde
            let n = crng.random_range(0..=10);
            let nodes: Vec<PluginGraphNodeConfig> = (0..n)
                .map(|id| PluginGraphNodeConfig {
                    id,
                    plugin_type: "gain".into(),
                    parameters: json!({}),
                    input_channels: crng.random_range(0..=8),
                    bypassed: crng.random_bool(0.2),
                })
                .collect();
            let n_edges = crng.random_range(0..=16);
            let edges: Vec<PluginGraphEdgeConfig> = (0..n_edges)
                .map(|_| {
                    PluginGraphEdgeConfig::new(
                        crng.random_range(0..=n.max(1)),
                        crng.random_range(0..=n.max(1)),
                    )
                })
                .collect();
            let graph = PluginGraphConfig { nodes, edges };
            let valid = graph.validate().is_ok();
            let encoded = serde_json::to_string(&graph).map_err(|e| e.to_string())?;
            let decoded: PluginGraphConfig =
                serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
            if decoded.validate().is_ok() != valid {
                return Err("PluginGraphConfig serde round-trip changed validate() result".into());
            }
            ops_done += 1;

            // 3. Matrix presets & resize
            let in_ch = crng.random_range(1..=8);
            let out_ch = crng.random_range(1..=8);
            let presets = available_matrix_presets(in_ch, out_ch);
            let preset = presets[crng.random_range(0..presets.len())];
            let mut matrix = vec![0.0f32; in_ch * out_ch];
            apply_matrix_preset(in_ch, out_ch, &mut matrix, preset);
            let detected = detect_matrix_preset(in_ch, out_ch, &matrix);
            if detected != preset {
                return Err(format!(
                    "matrix preset round-trip failed for {in_ch}x{out_ch}: {preset} -> {detected}"
                ));
            }
            let new_in = crng.random_range(1..=8);
            let new_out = crng.random_range(1..=8);
            resize_matrix(&mut matrix, in_ch, out_ch, new_in, new_out);
            if matrix.len() != new_in * new_out {
                return Err("resize_matrix produced wrong length".into());
            }
            ops_done += 1;

            Ok(())
        })?;
        stats.cases += 1;
        stats.ops += ops_done;
    }

    Ok(stats)
}

// ============================================================================
// Target 6: Project Persistence & Corrupted JSON Fuzzer
// ============================================================================

fn fuzz_project(seed: u64, cases: usize) -> Result<TargetStats, String> {
    let mut rng = StdRng::seed_from_u64(seed);
    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let mut stats = TargetStats {
        name: "project",
        ..Default::default()
    };

    for case_idx in 0..cases {
        let case_seed: u64 = rng.random();
        let path = tmp.path().join(format!("proj_{case_idx}.sotf"));
        run_guarded("project", seed, case_idx, || {
            let mut crng = StdRng::seed_from_u64(case_seed);
            let mut proj = Project::new(format!("Session_{case_idx}"), random_rate(&mut crng));
            let n_tracks = crng.random_range(0..=5);
            for t in 0..n_tracks {
                proj.tracks
                    .push(TrackConfig::new(format!("Track {t}"), crng.random_range(1..=6)));
            }
            proj.relativize_paths(tmp.path());
            proj.resolve_paths(tmp.path());
            proj.save(&path)?;
            let loaded = Project::load(&path)?;
            if loaded.name != proj.name || loaded.tracks.len() != proj.tracks.len() {
                return Err("Project save/load round-trip mismatch".into());
            }

            // Mutate serialized JSON bytes and verify deserialization never panics.
            let mut raw = std::fs::read(&path).map_err(|e| e.to_string())?;
            mutate_bytes(&mut raw, &mut crng);
            let _ = serde_json::from_slice::<Project>(&raw);
            Ok(())
        })?;
        let _ = std::fs::remove_file(&path);
        stats.cases += 1;
        stats.ops += 3;
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_fuzzer_smoke() {
        let stats = run_selected(FuzzTarget::All, 1, 20, false).expect("engine-fuzzer smoke failed");
        assert_eq!(stats.len(), 6);
        for s in stats {
            assert_eq!(s.cases, 20, "target {} ran wrong case count", s.name);
        }
    }
}

//! Deterministic multi-target fuzzer for `sotf-midi`.
//!
//! Targets:
//! - `wire`: `MidiMessage::from_bytes` + round-trip on mutated & random byte slices
//! - `ump`: `UmpMessage::decode` + re-encode on mutated & random 32-bit word packets
//! - `sysex`: Universal `SysEx`, MMC, and MTC decoders on arbitrary/mutated frames
//! - `smf`: `smf::parse_smf` on mutated valid Type-0/1 SMF files and random bytes
//! - `surfaces`: HUI and Mackie surface decoders & stream assemblers
//! - `mapping`: `MidiMapping` / `MidiMappingEngine` / `MidiConfig` JSON resilience

use sotf_audio_player_midi::mapping::{
    ValueScaling, apply_relative_delta, midi_to_param, param_to_midi,
};
use sotf_audio_player_midi::message::sysex::{
    decode_bulk_dump, decode_gm_system, decode_identity_reply, decode_identity_request,
    decode_master_control, decode_scale_dump, decode_scale_octave, decode_scale_octave_14,
    decode_single_note,
};
use sotf_audio_player_midi::smf::parse_smf;
use sotf_audio_player_midi::surfaces::{hui, mackie};
use sotf_audio_player_midi::{
    HuiFaderStream, HuiSwitchStream, MidiConfig, MidiMessage, MtcQuarterFrameAssembler, UmpMessage,
};
use std::panic::{AssertUnwindSafe, catch_unwind};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }
    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }
    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }
    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = self.next_u8();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    All,
    Wire,
    Ump,
    Sysex,
    Smf,
    Surfaces,
    Mapping,
}

fn main() {
    let mut seed = 1u64;
    let mut cases = 2_000usize;
    let mut target = Target::All;
    let mut verbose = false;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                seed = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--cases" => {
                i += 1;
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(2_000);
            }
            "--target" => {
                i += 1;
                target = match args.get(i).map(String::as_str) {
                    Some("all") | None => Target::All,
                    Some("wire") => Target::Wire,
                    Some("ump") => Target::Ump,
                    Some("sysex") => Target::Sysex,
                    Some("smf") => Target::Smf,
                    Some("surfaces") => Target::Surfaces,
                    Some("mapping") => Target::Mapping,
                    Some(other) => {
                        eprintln!("unknown target: {other}");
                        std::process::exit(2);
                    }
                };
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!(
                    "usage: midi-fuzzer [--seed <u64>] [--cases <usize>] [--target all|wire|ump|sysex|smf|surfaces|mapping] [--verbose]"
                );
                return;
            }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    match run(target, seed, cases, verbose) {
        Ok(total) => println!("midi-fuzzer ok: seed={seed}, cases_per_target={cases}, total_ops={total}"),
        Err(err) => {
            eprintln!("midi-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

fn guard<F: FnOnce() -> Result<(), String>>(
    target: &str,
    seed: u64,
    case: usize,
    f: F,
) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("target={target} seed={seed} case={case}: {e}")),
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic>".into());
            Err(format!("target={target} seed={seed} case={case}: PANIC: {msg}"))
        }
    }
}

fn run(target: Target, seed: u64, cases: usize, verbose: bool) -> Result<usize, String> {
    let mut total = 0usize;
    let list: &[Target] = match target {
        Target::All => &[
            Target::Wire,
            Target::Ump,
            Target::Sysex,
            Target::Smf,
            Target::Surfaces,
            Target::Mapping,
        ],
        single => std::slice::from_ref(match single {
            Target::Wire => &Target::Wire,
            Target::Ump => &Target::Ump,
            Target::Sysex => &Target::Sysex,
            Target::Smf => &Target::Smf,
            Target::Surfaces => &Target::Surfaces,
            Target::Mapping => &Target::Mapping,
            Target::All => unreachable!(),
        }),
    };

    for (idx, &t) in list.iter().enumerate() {
        let s = seed.wrapping_add((idx as u64 + 1).wrapping_mul(0x517C_C1B7_2722_0A95));
        let ops = match t {
            Target::Wire => fuzz_wire(s, cases)?,
            Target::Ump => fuzz_ump(s, cases)?,
            Target::Sysex => fuzz_sysex(s, cases)?,
            Target::Smf => fuzz_smf(s, cases)?,
            Target::Surfaces => fuzz_surfaces(s, cases)?,
            Target::Mapping => fuzz_mapping(s, cases)?,
            Target::All => unreachable!(),
        };
        if verbose {
            eprintln!("[midi-fuzzer] target #{idx} ok ({ops} ops)");
        }
        total += ops;
    }
    Ok(total)
}

fn fuzz_wire(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    for case in 0..cases {
        let len = rng.range(24);
        let mut bytes = vec![0u8; len];
        rng.fill_bytes(&mut bytes);
        guard("wire", seed, case, || {
            if let Ok(msg) = MidiMessage::from_bytes(&bytes) {
                let reencoded = msg.to_bytes();
                let decoded2 = MidiMessage::from_bytes(&reencoded)
                    .map_err(|e| format!("re-decode failed for {msg:?}: {e}"))?;
                if decoded2 != msg {
                    return Err(format!("round-trip mismatch: {msg:?} != {decoded2:?}"));
                }
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_ump(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    for case in 0..cases {
        let n = rng.range(8);
        let words: Vec<u32> = (0..n).map(|_| rng.next_u32()).collect();
        guard("ump", seed, case, || {
            if let Some((msg, used)) = UmpMessage::decode(&words) {
                if used == 0 || used > words.len() {
                    return Err(format!("invalid used word count {used} for len {}", words.len()));
                }
                let encoded = msg.encode().map_err(|e| format!("re-encode failed: {e}"))?;
                if encoded.is_empty() {
                    return Err("re-encoded UMP was empty".into());
                }
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_sysex(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let mut mtc = MtcQuarterFrameAssembler::new();
    for case in 0..cases {
        let len = rng.range(128);
        let mut bytes = vec![0u8; len];
        rng.fill_bytes(&mut bytes);
        if len >= 2 && rng.range(2) == 0 {
            bytes[0] = 0xF0;
            bytes[len - 1] = 0xF7;
        }
        guard("sysex", seed, case, || {
            let _ = decode_identity_request(&bytes);
            let _ = decode_identity_reply(&bytes);
            let _ = decode_gm_system(&bytes);
            let _ = decode_master_control(&bytes);
            let _ = decode_bulk_dump(&bytes);
            let _ = decode_scale_dump(&bytes);
            let _ = decode_scale_octave(&bytes);
            let _ = decode_scale_octave_14(&bytes);
            let _ = decode_single_note(&bytes);
            if let Ok(MidiMessage::MtcQuarterFrame { kind, value }) = MidiMessage::from_bytes(&bytes) {
                let _ = mtc.push(kind, value);
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_smf(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base_smf: Vec<u8> = vec![
        b'M', b'T', b'h', b'd', 0, 0, 0, 6, 0, 0, 0, 1, 0x01, 0xE0,
        b'M', b'T', b'r', b'k', 0, 0, 0, 8, 0, 0x90, 60, 100, 0, 0xFF, 0x2F, 0,
    ];
    for case in 0..cases {
        let mut bytes = if case % 2 == 0 {
            let mut b = base_smf.clone();
            let flips = 1 + rng.range(5);
            for _ in 0..flips {
                let idx = rng.range(b.len());
                b[idx] ^= 1u8 << rng.range(8);
            }
            b
        } else {
            let len = rng.range(256);
            let mut b = vec![0u8; len];
            rng.fill_bytes(&mut b);
            b
        };
        if rng.range(4) == 0 && bytes.len() > 2 {
            let new_len = rng.range(bytes.len());
            bytes.truncate(new_len);
        }
        guard("smf", seed, case, || {
            let _ = parse_smf(&bytes, 48_000);
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_surfaces(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let mut fader_stream = HuiFaderStream::new();
    let mut switch_stream = HuiSwitchStream::new();
    for case in 0..cases {
        let len = 1 + rng.range(16);
        let mut bytes = vec![0u8; len];
        rng.fill_bytes(&mut bytes);
        let strip = (rng.next_u8()) & 0x07;
        let val14 = (rng.next_u32() as u16) & 0x3FFF;
        guard("surfaces", seed, case, || {
            if let Ok(msg) = MidiMessage::from_bytes(&bytes) {
                let _ = hui::is_ping(&msg);
                let _ = hui::decode_meter(&msg);
                let _ = hui::decode_vpot(&msg);
                let _ = hui::decode_jog(&msg);
                let _ = hui::is_system_reset(&msg);
                let _ = fader_stream.push(&msg);
                let _ = switch_stream.push(&msg);
                let _ = mackie::decode_fader(&msg);
                let _ = mackie::decode_vpot(&msg);
                let _ = mackie::decode_jog(&msg);
                let _ = mackie::decode_ring(&msg);
                let _ = mackie::decode_meter(&msg);
            }
            let [hi, lo] = hui::fader_position(strip, val14).map_err(|e| e.to_string())?;
            let mut fresh = HuiFaderStream::new();
            if fresh.push(&hi).is_some() {
                return Err("first HUI fader half unexpectedly emitted".into());
            }
            if fresh.push(&lo) != Some((strip, val14)) {
                return Err("HUI fader pair failed round-trip".into());
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_mapping(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    for case in 0..cases {
        let midi_val = rng.next_u8() & 0x7F;
        let min = (rng.range(200) as f64) - 100.0;
        let max = min + 1.0 + (rng.range(200) as f64);
        let delta = (rng.range(100) as f64) - 50.0;
        let json_len = rng.range(128);
        let mut json_bytes = vec![0u8; json_len];
        rng.fill_bytes(&mut json_bytes);
        guard("mapping", seed, case, || {
            for scaling in [
                ValueScaling::Linear,
                ValueScaling::Toggle,
                ValueScaling::Stepped(4),
            ] {
                let v = midi_to_param(midi_val, min, max, scaling);
                if !v.is_finite() || v < min - 1e-9 || v > max + 1e-9 {
                    return Err(format!("midi_to_param out of range: {v} not in [{min}, {max}]"));
                }
                let back = param_to_midi(v, min, max, scaling);
                if back > 127 {
                    return Err(format!("param_to_midi out of 7-bit range: {back}"));
                }
            }
            let moved = apply_relative_delta(f64::midpoint(min, max), delta, min, max, 0.25);
            if !moved.is_finite() || moved < min || moved > max {
                return Err(format!("apply_relative_delta out of bounds: {moved}"));
            }
            let _ = serde_json::from_slice::<MidiConfig>(&json_bytes);
            Ok(())
        })?;
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_fuzzer_smoke() {
        let total = run(Target::All, 1, 200, false).expect("midi-fuzzer smoke failed");
        assert_eq!(total, 1_200);
    }
}

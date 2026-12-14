//! Deterministic multi-target fuzzer for `sotf-iamf`.
//!
//! Targets:
//! - `obu`: `parse_obu_header`, `parse_descriptors`, `parse_temporal_unit` on arbitrary/mutated bytes
//! - `stream`: `IamfDecoder::open_with_max_bytes` + `decode_next_into` + `seek(0)` on mutated valid LPCM IAMF streams
//! - `scalable`: `ChannelRenderer` scalable multi-layer rendering with random gains, modes, and layouts
//! - `mixer`: `GainCurve::gain_db_at` under randomized curve parameters

use sotf_host::speaker_config::get_speaker_config;
use sotf_iamf::IamfDecoder;
use sotf_iamf::mixer::GainCurve;
use sotf_iamf::obu::parser::{parse_descriptors, parse_obu_header, parse_temporal_unit};
use sotf_iamf::renderer::ElementRenderer;
use sotf_iamf::renderer::channel::ChannelRenderer;
use sotf_iamf::types::{AnimationType, ChannelLayer, IamfChannelLayout, ScalableChannelConfig};
use std::io::Cursor;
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
    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }
    fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32)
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

fn leb(mut v: u32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
    out
}

fn obu(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![ty << 3];
    out.extend(leb(payload.len() as u32));
    out.extend_from_slice(payload);
    out
}

fn build_valid_lpcm_iamf() -> Vec<u8> {
    let mut stream = Vec::new();
    // Sequence header
    stream.extend(obu(31, &[b'i', b'a', b'm', b'f', 0, 0]));
    // LPCM Codec config: 16-bit LE stereo @ 48 kHz, 8 samples/frame
    let mut cc = leb(0);
    cc.extend_from_slice(b"ipcm");
    cc.extend(leb(8));
    cc.extend_from_slice(&0i16.to_be_bytes());
    cc.push(1); // sample_format_flags = LE
    cc.push(16); // sample_size = 16 bits
    cc.extend_from_slice(&48_000u32.to_be_bytes());
    stream.extend(obu(0, &cc));
    // Audio element: id 0, stereo, 1 coupled substream
    let mut ae = leb(0);
    ae.push(0x00);
    ae.extend(leb(0));
    ae.extend(leb(1));
    ae.extend(leb(0));
    ae.extend(leb(0));
    ae.push(0x20); // num_layers = 1
    ae.extend_from_slice(&[0x10, 0x01, 0x01]); // Stereo, substream_count=1, coupled=1
    stream.extend(obu(1, &ae));
    // Mix presentation
    let mut sm = leb(1);
    sm.extend(leb(0));
    sm.push(0x00);
    sm.extend(leb(0));
    for pid in [10u32, 11] {
        sm.extend(leb(pid));
        sm.extend(leb(48_000));
        sm.push(0x80);
        sm.extend_from_slice(&0i16.to_be_bytes());
    }
    sm.extend(leb(1));
    sm.push(0x80);
    sm.extend_from_slice(&[0x00, 0xE9, 0x00, 0xFF, 0x00]);
    let mut mp = leb(0);
    mp.extend(leb(0));
    mp.extend(leb(1));
    mp.extend(sm);
    stream.extend(obu(2, &mp));
    // Temporal unit: delimiter + 8 stereo 16-bit PCM frames (32 bytes)
    stream.extend(obu(4, &[]));
    let mut af = leb(0);
    af.extend_from_slice(&[0x10, 0x08, 0xF0, 0xF7].repeat(8));
    stream.extend(obu(5, &af));
    stream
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

fn main() {
    let mut seed = 1u64;
    let mut cases = 1_000usize;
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
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1_000);
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!("usage: iamf-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]");
                return;
            }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    match run_all(seed, cases, verbose) {
        Ok(ops) => println!("iamf-fuzzer ok: seed={seed}, cases={cases}, total_ops={ops}"),
        Err(err) => {
            eprintln!("iamf-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

fn run_all(seed: u64, cases: usize, verbose: bool) -> Result<usize, String> {
    let mut total = 0;
    total += fuzz_obu(seed.wrapping_add(1), cases)?;
    if verbose {
        eprintln!("[iamf-fuzzer] obu ok ({cases} cases)");
    }
    total += fuzz_stream(seed.wrapping_add(2), cases)?;
    if verbose {
        eprintln!("[iamf-fuzzer] stream ok ({cases} cases)");
    }
    total += fuzz_scalable(seed.wrapping_add(3), cases)?;
    if verbose {
        eprintln!("[iamf-fuzzer] scalable ok ({cases} cases)");
    }
    total += fuzz_mixer(seed.wrapping_add(4), cases)?;
    if verbose {
        eprintln!("[iamf-fuzzer] mixer ok ({cases} cases)");
    }
    Ok(total)
}

fn fuzz_obu(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    for case in 0..cases {
        let len = rng.range(512);
        let mut bytes = vec![0u8; len];
        rng.fill_bytes(&mut bytes);
        guard("obu", seed, case, || {
            let _ = parse_obu_header(&bytes);
            let _ = parse_descriptors(&bytes);
            let _ = parse_temporal_unit(&bytes);
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_stream(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base = build_valid_lpcm_iamf();
    for case in 0..cases {
        let mut bytes = base.clone();
        if case > 0 {
            let flips = 1 + rng.range(6);
            for _ in 0..flips {
                let idx = rng.range(bytes.len());
                bytes[idx] ^= 1u8 << rng.range(8);
            }
            if rng.range(4) == 0 && bytes.len() > 2 {
                let n = rng.range(bytes.len());
                bytes.truncate(n);
            }
        }
        guard("stream", seed, case, || {
            if let Ok(mut dec) = IamfDecoder::open_with_max_bytes(Cursor::new(bytes), 8192) {
                let mut buf = Vec::new();
                for _ in 0..4 {
                    match dec.decode_next_into(&mut buf) {
                        Ok(frames) => {
                            let ch = usize::from(dec.spec().output_channels);
                            if buf.len() != frames * ch {
                                return Err(format!(
                                    "buffer len {} != frames*ch {}",
                                    buf.len(),
                                    frames * ch
                                ));
                            }
                            if !buf.iter().all(|s| s.is_finite()) {
                                return Err("IamfDecoder emitted non-finite sample".into());
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = dec.seek(0);
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_scalable(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let targets = ["2.0", "5.1", "7.1"];
    let valid_modes = [0u8, 1, 2, 4, 5, 6];
    for case in 0..cases {
        let g0 = -24.0 + rng.next_f32() * 36.0;
        let g1 = -24.0 + rng.next_f32() * 36.0;
        let mode = valid_modes[rng.range(valid_modes.len())];
        let target_id = targets[rng.range(targets.len())];
        let nf = 1 + rng.range(32);
        let amp = (rng.next_f32() - 0.5) * 2.0;
        guard("scalable", seed, case, || {
            let config = ScalableChannelConfig {
                num_layers: 3,
                layers: vec![
                    ChannelLayer {
                        loudspeaker_layout: IamfChannelLayout::Stereo,
                        output_gain_is_present: true,
                        recon_gain_is_present: false,
                        substream_count: 1,
                        coupled_substream_count: 1,
                        output_gain_flags: 0x30,
                        output_gain_db: g0,
                    },
                    ChannelLayer {
                        loudspeaker_layout: IamfChannelLayout::Layout5_1,
                        output_gain_is_present: true,
                        recon_gain_is_present: false,
                        substream_count: 3,
                        coupled_substream_count: 1,
                        output_gain_flags: 0x0C,
                        output_gain_db: g1,
                    },
                    ChannelLayer {
                        loudspeaker_layout: IamfChannelLayout::Layout7_1,
                        output_gain_is_present: false,
                        recon_gain_is_present: false,
                        substream_count: 1,
                        coupled_substream_count: 1,
                        output_gain_flags: 0,
                        output_gain_db: 0.0,
                    },
                ],
            };
            let target = get_speaker_config(target_id).unwrap();
            let mut r = ChannelRenderer::new(&config, target).map_err(|e| format!("{e}"))?;
            r.set_default_demixing(mode, None).map_err(|e| format!("{e}"))?;
            let pcm = vec![
                vec![amp; nf * 2],
                vec![-amp * 0.5; nf * 2],
                vec![amp * 0.25; nf],
                vec![amp * 0.1; nf],
                vec![-amp * 0.25; nf * 2],
            ];
            let mut out = vec![0.0f32; nf * r.output_channels()];
            r.render(&pcm, &mut out, nf).map_err(|e| format!("{e}"))?;
            if !out.iter().all(|s| s.is_finite()) {
                return Err("ChannelRenderer produced non-finite output".into());
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_mixer(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let anims = [AnimationType::Step, AnimationType::Linear, AnimationType::Bezier];
    for case in 0..cases {
        let curve = GainCurve {
            animation: anims[rng.range(anims.len())],
            start_db: -60.0 + rng.next_f32() * 84.0,
            end_db: -60.0 + rng.next_f32() * 84.0,
            control_db: -60.0 + rng.next_f32() * 84.0,
            control_time: -0.5 + rng.next_f32() * 2.0,
            duration: rng.range(4096) as u32,
        };
        let offset = rng.range(8192) as u64;
        guard("mixer", seed, case, || {
            let v = curve.gain_db_at(offset);
            if !v.is_finite() {
                return Err(format!("GainCurve produced non-finite {v}"));
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iamf_fuzzer_smoke() {
        let ops = run_all(1, 100, false).expect("iamf-fuzzer smoke failed");
        assert_eq!(ops, 400);
    }
}

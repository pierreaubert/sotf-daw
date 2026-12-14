//! Deterministic multi-target fuzzer for `plugins-bridge`.
//!
//! Fuzzes:
//! - `factory`: `create_plugin` across `available_plugin_types()` with default & mutated JSON
//! - `params`: `ParamBridge` `normalize`/`denormalize`/`set_normalized` + `process()` audio finiteness
//! - `state`: `try_save_state` / `load_state` + corrupted state payload resilience
//! - `buffers`: `interleave` / `deinterleave` across random shapes and error conditions

use plugins_bridge::buffers::{deinterleave, interleave};
use plugins_bridge::factory::available_plugin_types;
use plugins_bridge::state::{load_state, try_save_state};
use plugins_bridge::{ParamBridge, create_plugin};
use sotf_host::plugin::ProcessContext;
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
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32)) * 2.0 - 1.0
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
            Err(format!(
                "target={target} seed={seed} case={case}: PANIC: {msg}"
            ))
        }
    }
}

fn run_all(seed: u64, cases: usize, verbose: bool) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let mut ops = 0usize;

    // 1. Factory + state + audio processing across bridged plugin types
    let types = available_plugin_types();
    for case in 0..cases {
        let ty = types[rng.range(types.len())];
        let ch = [1usize, 2][rng.range(2)];
        let sr = [44_100.0f64, 48_000.0][rng.range(2)];
        let mut bad_json = vec![0u8; rng.range(64)];
        rng.fill_bytes(&mut bad_json);
        let bad_str = String::from_utf8_lossy(&bad_json).into_owned();
        let sig: Vec<f32> = (0..128 * ch).map(|_| rng.next_f32() * 0.5).collect();
        guard("factory", seed, case, || {
            // Mutated JSON must never panic
            let _ = create_plugin(ty, ch, sr, &bad_str);

            // Default JSON creation (some plugins require specific channels or IR files, so Err is ok)
            if let Ok(mut plugin) = create_plugin(ty, ch, sr, "{}")
                && plugin.initialize(sr).is_ok()
            {
                let in_ch = plugin.input_channels();
                let out_ch = plugin.output_channels();
                let nf = 64usize;
                let input: Vec<f32> = sig.iter().copied().cycle().take(nf * in_ch).collect();
                let mut output = vec![0.0f32; nf * out_ch];
                let ctx = ProcessContext::new(sr as u32, nf);
                if let Ok(rendered) = plugin.process(&input, &mut output, &ctx)
                    && !output[..rendered * out_ch].iter().all(|s| s.is_finite())
                {
                    return Err(format!("plugin {ty} emitted non-finite output"));
                }
                if let Ok(saved) = try_save_state(plugin.as_ref()) {
                    let _ = load_state(plugin.as_mut(), &saved);
                }
                let _ = load_state(plugin.as_mut(), &bad_json);
            }
            Ok(())
        })?;
        ops += 1;
    }
    if verbose {
        eprintln!("[bridge-fuzzer] factory+state ok ({cases} cases)");
    }

    // 2. ParamBridge set_normalized fuzzing on real bridged plugins
    let bridged_targets: [(&str, &[sotf_host::param_specs::ParamSpec]); 4] = [
        ("AnalogCompressor", sotf_plugin_analog_compressor::params::PARAMS),
        ("Gain", sotf_plugin_gain::params::PARAMS),
        ("Delay", sotf_plugin_delay::params::PARAMS),
        ("Limiter", sotf_plugin_limiter::params::PARAMS),
    ];
    for case in 0..cases {
        let (name, specs) = bridged_targets[rng.range(bridged_targets.len())];
        let bridge = ParamBridge::new(specs);
        let idx = rng.range(bridge.count());
        let t = match rng.range(6) {
            0 => 0.0,
            1 => 1.0,
            2 => -0.25,
            3 => 1.25,
            _ => rng.next_f64(),
        };
        guard("param_bridge", seed, case, || {
            let mut plugin = create_plugin(name, 2, 48_000.0, "{}")?;
            plugin.initialize(48_000.0)?;
            let _ = bridge.set_normalized(plugin.as_mut(), idx, t);
            let input = vec![0.25f32; 64 * 2];
            let mut output = vec![0.0f32; 64 * 2];
            plugin.process(&input, &mut output, &ProcessContext::new(48_000, 64))?;
            if !output.iter().all(|s| s.is_finite()) {
                return Err(format!("plugin {name} emitted non-finite output after set_normalized({idx}, {t})"));
            }
            Ok(())
        })?;
        ops += 1;
    }
    if verbose {
        eprintln!("[bridge-fuzzer] param_bridge ok ({cases} cases)");
    }

    // 3. Buffers interleave/deinterleave fuzzing
    for case in 0..cases {
        let ch = 1 + rng.range(8);
        let nf = 1 + rng.range(64);
        let planar: Vec<Vec<f32>> = (0..ch)
            .map(|_| (0..nf).map(|_| rng.next_f32()).collect())
            .collect();
        guard("buffers", seed, case, || {
            let refs: Vec<&[f32]> = planar.iter().map(Vec::as_slice).collect();
            let mut interleaved = vec![0.0f32; ch * nf];
            interleave(&refs, &mut interleaved)?;
            let mut back: Vec<Vec<f32>> = (0..ch).map(|_| vec![0.0f32; nf]).collect();
            let mut mut_refs: Vec<&mut [f32]> = back.iter_mut().map(Vec::as_mut_slice).collect();
            deinterleave(&interleaved, ch, &mut mut_refs)?;
            if back != planar {
                return Err("interleave/deinterleave round-trip mismatch".into());
            }
            Ok(())
        })?;
        ops += 1;
    }
    if verbose {
        eprintln!("[bridge-fuzzer] buffers ok ({cases} cases)");
    }

    Ok(ops)
}

fn main() {
    let mut seed = 1u64;
    let mut cases = 200usize;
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
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(200);
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!("usage: bridge-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]");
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
        Ok(ops) => println!("bridge-fuzzer ok: seed={seed}, total_ops={ops}"),
        Err(err) => {
            eprintln!("bridge-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_fuzzer_smoke() {
        let ops = run_all(1, 20, false).expect("bridge-fuzzer smoke failed");
        assert_eq!(ops, 60);
    }
}

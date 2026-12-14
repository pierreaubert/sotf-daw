//! Deterministic fuzzer for `sotf-room-eq-graph`.
//!
//! Fuzzes:
//! - Randomized linear & multi-driver `DspChainOutput` graphs (build + `DawHost` render + finiteness)
//! - Mutated/arbitrary `DspChainOutput` JSON payloads (panic-freedom)

use serde_json::{Value, json};
use sotf_audio::engine::build_plugin_graph_host;
use sotf_room_eq_graph::{DspChainOutput, build_room_eq_plugin_graph_config};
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
    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }
    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

fn random_plugin(rng: &mut Rng) -> Value {
    match rng.range(4) {
        0 => json!({
            "plugin_type": "gain",
            "parameters": {
                "gain_db": -18.0 + rng.next_f64() * 24.0,
                "invert": rng.bool()
            }
        }),
        1 => json!({
            "plugin_type": "eq",
            "parameters": {
                "filters": [{
                    "filter_type": "peak",
                    "freq": 60.0 + rng.next_f64() * 8000.0,
                    "q": 0.5 + rng.next_f64() * 4.0,
                    "db_gain": -12.0 + rng.next_f64() * 24.0
                }]
            }
        }),
        2 => json!({
            "plugin_type": "delay",
            "parameters": {
                "delay_ms": rng.next_f64() * 15.0
            }
        }),
        _ => json!({
            "plugin_type": "limiter",
            "parameters": {
                "threshold_db": -6.0 + rng.next_f64() * 5.0,
                "release_ms": 20.0 + rng.next_f64() * 100.0
            }
        }),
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

    // 1. Valid randomized RoomEQ chains (including multi-driver branches)
    for case in 0..cases {
        let n_l = rng.range(4);
        let n_r = rng.range(4);
        let n_g = rng.range(2);
        let with_drivers = rng.range(3) == 0;
        let l_plugins: Vec<Value> = (0..n_l).map(|_| random_plugin(&mut rng)).collect();
        let r_plugins: Vec<Value> = (0..n_r).map(|_| random_plugin(&mut rng)).collect();
        let g_plugins: Vec<Value> = (0..n_g).map(|_| random_plugin(&mut rng)).collect();
        let l_entry = if with_drivers {
            json!({
                "channel": "L",
                "plugins": l_plugins,
                "drivers": [
                    { "name": "woofer", "index": 0, "plugins": [random_plugin(&mut rng)] },
                    { "name": "tweeter", "index": 1, "plugins": [random_plugin(&mut rng)] }
                ]
            })
        } else {
            json!({ "channel": "L", "plugins": l_plugins })
        };
        let doc = json!({
            "version": "1.0",
            "channels": {
                "L": l_entry,
                "R": { "channel": "R", "plugins": r_plugins }
            },
            "global_plugins": g_plugins
        });
        guard("valid_graphs", seed, case, || {
            let output: DspChainOutput =
                serde_json::from_value(doc).map_err(|e| format!("from_value: {e}"))?;
            let graph = build_room_eq_plugin_graph_config(&output, 48_000.0)
                .map_err(|e| format!("build graph: {e}"))?;
            graph.validate()?;
            let (mut host, diags) = build_plugin_graph_host(&graph, 48_000, 2)
                .map_err(|e| format!("build host: {e:?}"))?;
            if !diags.is_empty() {
                return Err(format!("unexpected diagnostics: {diags:?}"));
            }
            let input: Vec<f32> = (0..128).map(|i| ((i as f32) * 0.13).sin() * 0.4).collect();
            let mut out = vec![0.0f32; input.len()];
            let frames = host.process(&input, &mut out)?;
            if frames != 64 {
                return Err(format!("expected 64 frames, got {frames}"));
            }
            if !out.iter().all(|s| s.is_finite()) {
                return Err("RoomEQ graph rendered non-finite output".into());
            }
            Ok(())
        })?;
        ops += 1;
    }
    if verbose {
        eprintln!("[room-eq-graph-fuzzer] valid_graphs ok ({cases} cases)");
    }

    // 2. Mutated JSON resilience
    let base = serde_json::to_vec(&json!({
        "version": "1.0",
        "channels": {
            "L": { "channel": "L", "plugins": [{ "plugin_type": "gain", "parameters": { "gain_db": -3.0, "invert": true } }] },
            "R": { "channel": "R", "plugins": [] }
        },
        "global_plugins": []
    }))
    .unwrap();
    for case in 0..cases {
        let mut bytes = base.clone();
        let flips = 1 + rng.range(8);
        for _ in 0..flips {
            let i = rng.range(bytes.len());
            bytes[i] = rng.next_u8();
        }
        guard("mutated_json", seed, case, || {
            if let Ok(output) = serde_json::from_slice::<DspChainOutput>(&bytes) {
                let _ = build_room_eq_plugin_graph_config(&output, 48_000.0);
            }
            Ok(())
        })?;
        ops += 1;
    }
    if verbose {
        eprintln!("[room-eq-graph-fuzzer] mutated_json ok ({cases} cases)");
    }

    Ok(ops)
}

fn main() {
    let mut seed = 1u64;
    let mut cases = 150usize;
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
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(150);
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!(
                    "usage: room-eq-graph-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]"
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
    match run_all(seed, cases, verbose) {
        Ok(ops) => println!("room-eq-graph-fuzzer ok: seed={seed}, total_ops={ops}"),
        Err(err) => {
            eprintln!("room-eq-graph-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_eq_graph_fuzzer_smoke() {
        let ops = run_all(1, 20, false).expect("room-eq-graph-fuzzer smoke failed");
        assert_eq!(ops, 40);
    }
}

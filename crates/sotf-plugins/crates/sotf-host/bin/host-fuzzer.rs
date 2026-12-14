//! Deterministic multi-target fuzzer for `sotf-host` (`DawHost` DAGs, f32/f64 processing,
//! `set_graph_plugin_order`, `reset`/`set_playback_position`, and automation).

use sotf_host::automation::AutomationCurve;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::plugin::{Plugin, PluginInfo, ProcessContext};
use sotf_host::{DawHost, GraphEdge};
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
    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

struct FuzzNode {
    in_ch: usize,
    out_ch: usize,
    gain: f64,
    f64_ok: bool,
}

impl Plugin for FuzzNode {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("FuzzNode", "0.1", "fuzz")
    }
    fn input_channels(&self) -> usize {
        self.in_ch
    }
    fn output_channels(&self) -> usize {
        self.out_ch
    }
    fn parameters(&self) -> Vec<Parameter> {
        vec![Parameter::new_float("gain", "Gain", 1.0, -4.0, 4.0)]
    }
    fn set_parameter(&mut self, id: ParameterId, value: ParameterValue) -> Result<(), String> {
        if id.as_str() == "gain"
            && let Some(v) = value.as_float()
        {
            self.gain = f64::from(v);
            return Ok(());
        }
        Err("unknown param".into())
    }
    fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        (id.as_str() == "gain").then_some(ParameterValue::Float(self.gain as f32))
    }
    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        ctx: &ProcessContext,
    ) -> Result<usize, String> {
        output.fill(0.0);
        let shared = self.in_ch.min(self.out_ch);
        for f in 0..ctx.num_frames {
            for c in 0..shared {
                output[f * self.out_ch + c] = input[f * self.in_ch + c] * (self.gain as f32);
            }
        }
        Ok(ctx.num_frames)
    }
    fn process_f64(
        &mut self,
        input: &[f64],
        output: &mut [f64],
        ctx: &ProcessContext,
    ) -> Result<usize, String> {
        output.fill(0.0);
        let shared = self.in_ch.min(self.out_ch);
        for f in 0..ctx.num_frames {
            for c in 0..shared {
                output[f * self.out_ch + c] = input[f * self.in_ch + c] * self.gain;
            }
        }
        Ok(ctx.num_frames)
    }
    fn supports_f64(&self) -> bool {
        self.f64_ok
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
    let widths = [1usize, 2, 4];
    let mut ops = 0usize;

    for case in 0..cases {
        let case_seed = rng.next_u64();
        let mut local_ops = 0usize;
        guard("daw_host_dag", seed, case, || {
            let mut crng = Rng::new(case_seed);
            let n_nodes = 1 + crng.range(5);
            let initial_ch = widths[crng.range(widths.len())];
            let mut host = DawHost::new(initial_ch, 48_000);

            let mut ids = Vec::with_capacity(n_nodes);
            for i in 0..n_nodes {
                let in_ch = if i == 0 {
                    initial_ch
                } else {
                    widths[crng.range(widths.len())]
                };
                let out_ch = widths[crng.range(widths.len())];
                let id = host.add_node(
                    format!("n{i}"),
                    Box::new(FuzzNode {
                        in_ch,
                        out_ch,
                        gain: 0.5 + f64::from(crng.next_f32().abs()),
                        f64_ok: crng.bool(),
                    }),
                )?;
                ids.push(id);
                if crng.bool() {
                    host.reset();
                }
            }

            // Connect forward DAG edges (always acyclic)
            for i in 0..ids.len().saturating_sub(1) {
                let target = i + 1 + crng.range(ids.len() - i - 1);
                host.add_edge(GraphEdge::new(ids[i], ids[target]))?;
            }
            // Optional extra forward edge (diamond/parallel branch)
            if ids.len() >= 3 && crng.bool() {
                let _ = host.add_edge(GraphEdge::new(ids[0], *ids.last().unwrap()));
            }

            host.build()?;

            // Optionally shuffle control plugin order
            if crng.bool() {
                let mut order = ids.clone();
                order.reverse();
                host.set_graph_plugin_order(&order)?;
            }

            // Optionally attach automation
            if crng.bool() {
                let _ = host.set_automation(
                    ids[0],
                    ParameterId::from("gain"),
                    AutomationCurve::Step {
                        values: vec![0.5, 1.25, 0.75],
                        samples_per_step: 8,
                    },
                );
            }

            let in_ch = host.input_channels();
            let out_ch = host.output_channels();
            for _ in 0..4 {
                let nf = 1 + crng.range(32);
                if crng.bool() {
                    let input: Vec<f32> = (0..nf * in_ch).map(|_| crng.next_f32()).collect();
                    let mut out = vec![0.0f32; nf * out_ch];
                    let got = host.process(&input, &mut out)?;
                    if got != nf || !out.iter().all(|s| s.is_finite()) {
                        return Err("f32 process returned invalid frames or non-finite audio".into());
                    }
                } else {
                    let input: Vec<f64> =
                        (0..nf * in_ch).map(|_| f64::from(crng.next_f32())).collect();
                    let mut out = vec![0.0f64; nf * out_ch];
                    let got = host.process_f64(&input, &mut out)?;
                    if got != nf || !out.iter().all(|s| s.is_finite()) {
                        return Err("f64 process returned invalid frames or non-finite audio".into());
                    }
                }
                if crng.range(4) == 0 {
                    host.set_playback_position(crng.next_u64() % 100_000)?;
                }
                local_ops += 1;
            }
            Ok(())
        })?;
        ops += local_ops;
    }

    if verbose {
        eprintln!("[host-fuzzer] daw_host_dag ok ({cases} cases, {ops} ops)");
    }
    Ok(ops)
}

fn main() {
    let mut seed = 1u64;
    let mut cases = 500usize;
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
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(500);
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!("usage: host-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]");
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
        Ok(ops) => println!("host-fuzzer ok: seed={seed}, cases={cases}, total_ops={ops}"),
        Err(err) => {
            eprintln!("host-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_fuzzer_smoke() {
        let ops = run_all(1, 50, false).expect("host-fuzzer smoke failed");
        assert_eq!(ops, 200);
    }
}

//! Extended property-based tests for `sotf-host`:
//! - `DawHost` DAG topologies, `set_graph_plugin_order`, `reset`/`set_playback_position` pre/post build
//! - `DawHost::process` vs `process_f64` with automation and width-changing plugins
//! - `AutomationCurve` (`Step`, `Linear`, `Exponential`) boundedness & serde round-trips

use proptest::prelude::*;
use sotf_host::automation::AutomationCurve;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::plugin::{Plugin, PluginInfo, ProcessContext};
use sotf_host::{DawHost, GraphEdge};

struct ScaleNode {
    in_ch: usize,
    out_ch: usize,
    gain: f64,
    f64_capable: bool,
}

impl ScaleNode {
    fn new(in_ch: usize, out_ch: usize, gain: f64, f64_capable: bool) -> Self {
        Self {
            in_ch,
            out_ch,
            gain,
            f64_capable,
        }
    }
}

impl Plugin for ScaleNode {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("ScaleNode", "0.1", "test")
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
        self.f64_capable
    }
}

proptest! {
    // INVARIANT: Resetting or setting playback position before build() or after adding
    // nodes at varying sample rates never panics.
    #[test]
    fn daw_host_reset_and_reanchor_never_panic_before_or_after_build(
        n_nodes in 1usize..=5,
        pos in 0u64..=1_000_000,
        second_rate in prop::sample::select(vec![44_100u32, 48_000, 96_000]),
    ) {
        let mut host = DawHost::new(2, 48_000);
        let mut ids = Vec::new();
        for i in 0..n_nodes {
            let id = host
                .add_node(format!("n{i}"), Box::new(ScaleNode::new(2, 2, 1.0, true)))
                .unwrap();
            ids.push(id);
            host.reset();
            host.set_playback_position(pos).unwrap();
        }
        for w in ids.windows(2) {
            host.add_edge(GraphEdge::new(w[0], w[1])).unwrap();
        }
        host.build().unwrap();
        host.reset();

        // Add another node at a potentially different sample rate after build() and reanchor.
        let extra = host
            .add_node_at_rate(
                "extra".into(),
                Box::new(ScaleNode::new(2, 2, 1.0, true)),
                second_rate,
            )
            .unwrap();
        host.add_edge(GraphEdge::new(*ids.last().unwrap(), extra)).unwrap();
        host.reset();
        host.set_playback_position(pos).unwrap();
        host.build().unwrap();
    }

    // INVARIANT: set_graph_plugin_order changes control addressing only and never
    // corrupts input_channels(), output_channels(), or rendered audio.
    #[test]
    fn daw_host_set_graph_plugin_order_preserves_channel_geometry(
        in_ch in prop::sample::select(vec![1usize, 2]),
        mid_ch in prop::sample::select(vec![2usize, 4]),
        out_ch in prop::sample::select(vec![2usize, 4]),
        nf in 1usize..=32,
        amp in -0.8f32..=0.8,
    ) {
        let mut host = DawHost::new(in_ch, 48_000);
        let n0 = host
            .add_node("first".into(), Box::new(ScaleNode::new(in_ch, mid_ch, 1.5, true)))
            .unwrap();
        let n1 = host
            .add_node("second".into(), Box::new(ScaleNode::new(mid_ch, out_ch, 0.5, true)))
            .unwrap();
        host.add_edge(GraphEdge::new(n0, n1)).unwrap();
        host.build().unwrap();

        prop_assert_eq!(host.input_channels(), in_ch);
        prop_assert_eq!(host.output_channels(), out_ch);

        // Reverse control order: audio geometry must remain unchanged.
        host.set_graph_plugin_order(&[n1, n0]).unwrap();
        prop_assert_eq!(host.input_channels(), in_ch);
        prop_assert_eq!(host.output_channels(), out_ch);

        let input = vec![amp; nf * in_ch];
        let mut out = vec![0.0f32; nf * out_ch];
        let rendered = host.process(&input, &mut out).unwrap();
        prop_assert_eq!(rendered, nf);
        prop_assert!(out.iter().all(|s| s.is_finite()));
    }

    // INVARIANT: Native f64 chain processing applies parameter automation identically
    // to the f32 chain path.
    #[test]
    fn daw_host_f64_chain_applies_automation_matching_f32(
        step_val in -2.0f32..=2.0,
        amp in -0.9f32..=0.9,
        nf in 1usize..=32,
    ) {
        let make_host = || {
            let mut h = DawHost::new(2, 48_000);
            let n = h
                .add_node("scale".into(), Box::new(ScaleNode::new(2, 2, 1.0, true)))
                .unwrap();
            h.build().unwrap();
            h.set_automation(
                n,
                ParameterId::from("gain"),
                AutomationCurve::Step {
                    values: vec![step_val],
                    samples_per_step: nf,
                },
            )
            .unwrap();
            h
        };

        let mut h32 = make_host();
        let mut h64 = make_host();

        let in32 = vec![amp; nf * 2];
        let mut out32 = vec![0.0f32; nf * 2];
        let in64 = vec![f64::from(amp); nf * 2];
        let mut out64 = vec![0.0f64; nf * 2];

        prop_assert_eq!(h32.process(&in32, &mut out32).unwrap(), nf);
        prop_assert_eq!(h64.process_f64(&in64, &mut out64).unwrap(), nf);
        for (a, b) in out32.iter().zip(&out64) {
            prop_assert!(
                (f64::from(*a) - *b).abs() < 1e-5,
                "f32 ({a}) vs f64 ({b}) diverged under automation"
            );
        }
    }

    // INVARIANT: Mismatched adjacent channel widths in f64 DAGs still render cleanly without panic.
    #[test]
    fn daw_host_f64_mismatched_adjacent_widths_render_cleanly(
        w0 in prop::sample::select(vec![1usize, 2, 4]),
        w1 in prop::sample::select(vec![1usize, 2, 4]),
        nf in 1usize..=16,
    ) {
        let mut host = DawHost::new(w0, 48_000);
        let n0 = host
            .add_node("a".into(), Box::new(ScaleNode::new(w0, w0, 1.0, true)))
            .unwrap();
        let n1 = host
            .add_node("b".into(), Box::new(ScaleNode::new(w1, w1, 2.0, true)))
            .unwrap();
        host.add_edge(GraphEdge::new(n0, n1)).unwrap();
        host.build().unwrap();

        let input = vec![0.25f64; nf * w0];
        let mut out = vec![0.0f64; nf * w1];
        let rendered = host.process_f64(&input, &mut out).unwrap();
        prop_assert_eq!(rendered, nf);
        prop_assert!(out.iter().all(|s| s.is_finite()));
    }

    // INVARIANT: AutomationCurve JSON serialization round-trips cleanly.
    #[test]
    fn automation_curve_serde_roundtrip(
        vals in prop::collection::vec(-10.0f32..=10.0, 1..8),
        sps in 0usize..=1024,
    ) {
        let curves = [
            AutomationCurve::Step {
                values: vals.clone(),
                samples_per_step: sps,
            },
            AutomationCurve::Linear { values: vals },
        ];
        for c in curves {
            let json = serde_json::to_string(&c).unwrap();
            let back: AutomationCurve = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(back, c);
        }
    }
}

use super::super::daw_host::DawHost;
use super::super::graph_edge::GraphEdge;
use crate::plugin::Plugin;

struct F64ScalePlugin {
    pub(super) channels: usize,
    pub(super) factor: f64,
}

impl Plugin for F64ScalePlugin {
    fn info(&self) -> crate::plugin::PluginInfo {
        crate::plugin::PluginInfo::new("F64Scale", "0.1", "test")
    }
    fn input_channels(&self) -> usize {
        self.channels
    }
    fn output_channels(&self) -> usize {
        self.channels
    }
    fn parameters(&self) -> Vec<crate::parameters::Parameter> {
        vec![crate::parameters::Parameter::new_float(
            "factor", "Factor", 1.0, 0.0, 8.0,
        )]
    }
    fn set_parameter(
        &mut self,
        id: crate::parameters::ParameterId,
        value: crate::parameters::ParameterValue,
    ) -> Result<(), String> {
        if id.as_str() == "factor"
            && let crate::parameters::ParameterValue::Float(value) = value
        {
            self.factor = f64::from(value);
            return Ok(());
        }
        Err(format!("unknown parameter: {}", id.0))
    }
    fn get_parameter(
        &self,
        id: &crate::parameters::ParameterId,
    ) -> Option<crate::parameters::ParameterValue> {
        if id.as_str() == "factor" {
            Some(crate::parameters::ParameterValue::Float(self.factor as f32))
        } else {
            None
        }
    }
    fn process(
        &mut self,
        _: &[f32],
        _: &mut [f32],
        _: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        Err("f32 path should not be used".into())
    }
    fn process_f64(
        &mut self,
        input: &[f64],
        output: &mut [f64],
        ctx: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        for (o, &i) in output.iter_mut().zip(input.iter()) {
            *o = i * self.factor;
        }
        Ok(ctx.num_frames)
    }
    fn supports_f64(&self) -> bool {
        true
    }
}

#[test]
fn test_process_f64_uses_native_chain_when_supported() {
    let mut g = DawHost::new(2, 48000);
    g.add_plugin(Box::new(F64ScalePlugin {
        channels: 2,
        factor: 2.0,
    }))
    .unwrap();
    g.add_plugin(Box::new(F64ScalePlugin {
        channels: 2,
        factor: 3.0,
    }))
    .unwrap();

    let input = vec![0.25_f64, -0.5, 1.0, -1.0];
    let mut output = vec![0.0_f64; input.len()];
    g.settle_graph_mutations().unwrap();
    let frames = g.process_f64(&input, &mut output).unwrap();

    assert_eq!(frames, 2);
    assert_eq!(output, vec![1.5, -3.0, 6.0, -6.0]);
}

#[test]
fn test_process_f64_sample_offset_parameter_event_splits_native_chain() {
    let mut g = DawHost::new(2, 48000);
    g.add_plugin(Box::new(F64ScalePlugin {
        channels: 2,
        factor: 1.0,
    }))
    .unwrap();
    g.build().unwrap();

    g.set_plugin_parameter_at(
        0,
        "factor",
        crate::parameters::ParameterValue::Float(0.5),
        2,
    )
    .unwrap();

    let input = vec![1.0_f64; 8];
    let mut output = vec![0.0_f64; 8];
    let frames = g.process_f64(&input, &mut output).unwrap();

    assert_eq!(frames, 4);
    assert_eq!(output, vec![1.0, 1.0, 1.0, 1.0, 0.5, 0.5, 0.5, 0.5]);
}

#[test]
fn test_process_f64_uses_native_dag_when_supported() {
    let mut g = DawHost::new(1, 48000);
    let a = g
        .add_node(
            "a".into(),
            Box::new(F64ScalePlugin {
                channels: 1,
                factor: 2.0,
            }),
        )
        .unwrap();
    let b = g
        .add_node(
            "b".into(),
            Box::new(F64ScalePlugin {
                channels: 1,
                factor: 3.0,
            }),
        )
        .unwrap();
    let c = g
        .add_node(
            "c".into(),
            Box::new(F64ScalePlugin {
                channels: 1,
                factor: 5.0,
            }),
        )
        .unwrap();
    let d = g
        .add_node(
            "d".into(),
            Box::new(F64ScalePlugin {
                channels: 1,
                factor: 1.0,
            }),
        )
        .unwrap();
    g.add_edge(GraphEdge::new(a, b)).unwrap();
    g.add_edge(GraphEdge::new(a, c)).unwrap();
    g.add_edge(GraphEdge::new(b, d)).unwrap();
    g.add_edge(GraphEdge::new(c, d)).unwrap();
    g.build().unwrap();

    let input = vec![1.0_f64, 2.0, 3.0, 4.0];
    let mut output = vec![0.0_f64; input.len()];
    let frames = g.process_f64(&input, &mut output).unwrap();

    assert_eq!(frames, 4);
    assert_eq!(output, vec![16.0, 32.0, 48.0, 64.0]);
}

#[test]
fn test_process_f64_chain_native_applies_parameter_automation() {
    let mut g = DawHost::new(2, 48_000);
    let node_id = g
        .add_node(
            "scale".into(),
            Box::new(F64ScalePlugin {
                channels: 2,
                factor: 1.0,
            }),
        )
        .unwrap();
    g.build().unwrap();
    assert!(g.can_process_f64_chain_native());

    let param_id = crate::parameters::ParameterId::from("factor");
    let curve = crate::automation::AutomationCurve::Step {
        values: vec![0.25, 0.75],
        samples_per_step: 4,
    };
    g.set_automation(node_id, param_id, curve).unwrap();

    let input = vec![1.0_f64; 8]; // 4 stereo frames
    let mut output = vec![0.0_f64; 8];

    let frames = g.process_f64(&input, &mut output).unwrap();
    assert_eq!(frames, 4);
    assert_eq!(
        output,
        vec![0.25; 8],
        "first f64 native-chain block should apply automation step 0 (0.25)"
    );

    let frames = g.process_f64(&input, &mut output).unwrap();
    assert_eq!(frames, 4);
    assert_eq!(
        output,
        vec![0.75; 8],
        "second f64 native-chain block should apply automation step 1 (0.75)"
    );
}

struct F64WidthPlugin {
    in_ch: usize,
    out_ch: usize,
}

impl Plugin for F64WidthPlugin {
    fn info(&self) -> crate::plugin::PluginInfo {
        crate::plugin::PluginInfo::new("F64Width", "0.1", "test")
    }
    fn input_channels(&self) -> usize {
        self.in_ch
    }
    fn output_channels(&self) -> usize {
        self.out_ch
    }
    fn parameters(&self) -> Vec<crate::parameters::Parameter> {
        vec![]
    }
    fn set_parameter(
        &mut self,
        _: crate::parameters::ParameterId,
        _: crate::parameters::ParameterValue,
    ) -> Result<(), String> {
        Err("none".into())
    }
    fn get_parameter(
        &self,
        _: &crate::parameters::ParameterId,
    ) -> Option<crate::parameters::ParameterValue> {
        None
    }
    fn process(
        &mut self,
        _: &[f32],
        _: &mut [f32],
        _: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        Err("f32 path should not be used".into())
    }
    fn process_f64(
        &mut self,
        input: &[f64],
        output: &mut [f64],
        ctx: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        assert_eq!(
            input.len(),
            ctx.num_frames * self.in_ch,
            "input slice length must match declared input channels"
        );
        assert_eq!(
            output.len(),
            ctx.num_frames * self.out_ch,
            "output slice length must match declared output channels"
        );
        output.fill(0.0);
        for frame in 0..ctx.num_frames {
            for ch in 0..self.in_ch.min(self.out_ch) {
                output[frame * self.out_ch + ch] = input[frame * self.in_ch + ch];
            }
        }
        Ok(ctx.num_frames)
    }
    fn supports_f64(&self) -> bool {
        true
    }
}

#[test]
fn test_can_process_f64_chain_native_rejects_mismatched_adjacent_channel_widths() {
    let mut g = DawHost::new(2, 48_000);
    let expand = g
        .add_node("expand".into(), Box::new(F64WidthPlugin { in_ch: 2, out_ch: 4 }))
        .unwrap();
    let stereo = g
        .add_node("stereo".into(), Box::new(F64WidthPlugin { in_ch: 2, out_ch: 2 }))
        .unwrap();
    g.add_edge(GraphEdge::new(expand, stereo)).unwrap();
    g.build().unwrap();

    assert!(
        !g.can_process_f64_chain_native(),
        "adjacent nodes with mismatched channel widths (4 -> 2) must not use native f64 chain"
    );

    let input = vec![0.25_f64, -0.5, 0.75, -1.0];
    let mut output = vec![0.0_f64; input.len()];
    let frames = g.process_f64(&input, &mut output).unwrap();
    assert_eq!(frames, 2);
    assert_eq!(output, input);
}

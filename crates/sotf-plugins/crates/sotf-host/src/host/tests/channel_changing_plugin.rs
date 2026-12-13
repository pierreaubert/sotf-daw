use super::super::daw_host::DawHost;
use crate::plugin::Plugin;

#[test]
fn test_bypass_channel_mismatch_rejected() {
    let mut g = DawHost::new(2, 48000);
    // Use VariableFramePlugin as it has same in/out channels, but let's
    // create a channel-changing scenario using add_node directly
    let id = g
        .add_node(
            "upmix".into(),
            Box::new(ChannelChangingPlugin {
                in_ch: 2,
                out_ch: 5,
            }),
        )
        .unwrap();
    let result = g.bypass_node(id);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("Cannot bypass"));
}

/// Mock plugin with different input/output channel counts (e.g., upmixer).
struct ChannelChangingPlugin {
    pub(super) in_ch: usize,
    pub(super) out_ch: usize,
}

impl Plugin for ChannelChangingPlugin {
    fn info(&self) -> crate::plugin::PluginInfo {
        crate::plugin::PluginInfo::new("ChannelChanger", "0.1", "test")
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
        _input: &[f32],
        output: &mut [f32],
        ctx: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        output.fill(0.0);
        Ok(ctx.num_frames)
    }
}

struct CheckingChannelChangingPlugin {
    in_ch: usize,
    out_ch: usize,
}

impl Plugin for CheckingChannelChangingPlugin {
    fn info(&self) -> crate::plugin::PluginInfo {
        crate::plugin::PluginInfo::new("CheckingChannelChanger", "0.1", "test")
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
        input: &[f32],
        output: &mut [f32],
        ctx: &crate::plugin::ProcessContext,
    ) -> Result<usize, String> {
        assert_eq!(input.len(), ctx.num_frames * self.in_ch);
        assert_eq!(output.len(), ctx.num_frames * self.out_ch);
        output.fill(0.0);
        for frame in 0..ctx.num_frames {
            for ch in 0..self.in_ch.min(self.out_ch) {
                output[frame * self.out_ch + ch] = input[frame * self.in_ch + ch];
            }
        }
        Ok(ctx.num_frames)
    }
}

#[test]
fn test_input_output_channels_and_process_survive_set_graph_plugin_order() {
    use super::super::graph_edge::GraphEdge;

    let mut host = DawHost::new(2, 48_000);
    let up = host
        .add_node(
            "up".into(),
            Box::new(CheckingChannelChangingPlugin { in_ch: 2, out_ch: 4 }),
        )
        .unwrap();
    let down = host
        .add_node(
            "down".into(),
            Box::new(CheckingChannelChangingPlugin { in_ch: 4, out_ch: 1 }),
        )
        .unwrap();
    host.add_edge(GraphEdge::new(up, down)).unwrap();
    host.build().unwrap();

    assert_eq!(host.input_channels(), 2);
    assert_eq!(host.output_channels(), 1);

    // Reorder control indices so `down` is first and `up` is last in `chain_nodes`.
    host.set_graph_plugin_order(&[down, up]).unwrap();

    assert_eq!(
        host.input_channels(),
        2,
        "input_channels must reflect graph input nodes, not chain_nodes[0]"
    );
    assert_eq!(
        host.output_channels(),
        1,
        "output_channels must reflect graph output nodes, not chain_nodes.last()"
    );

    let input = vec![0.25_f32, 0.5, 0.75, 1.0, -0.25, -0.5]; // 3 stereo frames
    let mut output = vec![0.0_f32; 3]; // 3 mono frames
    let frames = host.process(&input, &mut output).unwrap();
    assert_eq!(frames, 3);
    assert_eq!(output, vec![0.25, 0.75, -0.25]);
}

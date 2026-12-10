use super::super::daw_host::DawHost;
use super::super::graph_edge::GraphEdge;
use super::super::node_buffer::NodeBuffer;
use super::scaler_plugin::ScalerPlugin;
use std::collections::HashSet;

#[test]
fn process_does_not_build_on_processing_thread() {
    let mut g = DawHost::new(2, 48000);
    g.add_plugin(Box::new(ScalerPlugin::new(2, 2.0))).unwrap();

    let input = vec![1.0, 2.0, 3.0, 4.0];
    let mut output = vec![9.0; 4];
    let builds_before = g.test_build_count();
    let err = g.process(&input, &mut output).unwrap_err();
    assert!(
        err.contains("settle_graph_mutations"),
        "unbuilt process must name the control-thread settle step: {err}"
    );
    assert_eq!(output, vec![0.0; 4], "unbuilt process must silence");
    assert_eq!(
        g.test_build_count(),
        builds_before,
        "process must not invoke build() on the processing thread"
    );

    g.settle_graph_mutations().unwrap();
    assert_eq!(g.test_build_count(), builds_before + 1);

    let frames = g.process(&input, &mut output).unwrap();
    assert_eq!(frames, 2);
    assert_eq!(output, vec![2.0, 4.0, 6.0, 8.0]);
    assert_eq!(g.test_build_count(), builds_before + 1);
}

#[test]
fn queued_mutation_while_processing_waits_for_control_settle() {
    let mut g = DawHost::new(2, 48000);
    g.add_plugin(Box::new(ScalerPlugin::new(2, 1.0))).unwrap();
    g.build().unwrap();
    let mut sender = g.take_graph_mutation_sender().unwrap();

    let input = vec![1.0, 2.0, 3.0, 4.0];
    let mut output = vec![0.0; 4];
    assert_eq!(g.process(&input, &mut output).unwrap(), 2);

    let extra = sender
        .queue_add_node("extra".into(), Box::new(ScalerPlugin::new(2, 3.0)))
        .unwrap();
    let builds_before = g.test_build_count();
    let mut blocked = vec![9.0; 4];
    let err = g.process(&input, &mut blocked).unwrap_err();
    assert!(err.contains("settle_graph_mutations"), "{err}");
    assert_eq!(blocked, vec![0.0; 4]);
    assert_eq!(g.test_build_count(), builds_before);
    assert!(
        !g.nodes.contains_key(&extra),
        "queued mutation must not apply on the processing thread"
    );

    for _ in 0..8 {
        let mut out = vec![9.0; 4];
        assert!(g.process(&input, &mut out).is_err());
        assert_eq!(out, vec![0.0; 4]);
    }
    assert_eq!(g.test_build_count(), builds_before);

    g.settle_graph_mutations().unwrap();
    assert!(g.nodes.contains_key(&extra));
    assert_eq!(g.process(&input, &mut output).unwrap(), 2);
}

#[test]
fn parallel_stage_node_buffers_are_unique_for_shared_input_branches() {
    let mut g = DawHost::new(1, 48000);
    let inp = g
        .add_node("input".into(), Box::new(ScalerPlugin::new(1, 1.0)))
        .unwrap();
    let a = g
        .add_node("a".into(), Box::new(ScalerPlugin::new(1, 2.0)))
        .unwrap();
    let b = g
        .add_node("b".into(), Box::new(ScalerPlugin::new(1, 3.0)))
        .unwrap();
    let out = g
        .add_node("output".into(), Box::new(ScalerPlugin::new(1, 1.0)))
        .unwrap();
    g.add_edge(GraphEdge::new(inp, a)).unwrap();
    g.add_edge(GraphEdge::new(inp, b)).unwrap();
    g.add_edge(GraphEdge::new(a, out)).unwrap();
    g.add_edge(GraphEdge::new(b, out)).unwrap();
    g.build().unwrap();

    for stage in &g.stages {
        let unique: HashSet<_> = stage.nodes.iter().collect();
        assert_eq!(
            unique.len(),
            stage.nodes.len(),
            "stage nodes must be unique for aliasing soundness"
        );
    }
    let bufs = g.process_buffers.as_ref().unwrap();
    for stage in &g.stages {
        let mut ptrs = HashSet::new();
        for &nid in &stage.nodes {
            let buffer = bufs.node_buffers[nid].as_ref().unwrap();
            assert!(
                ptrs.insert(buffer.data.as_ptr() as usize),
                "stage node {nid} shares a node buffer with a stage peer"
            );
            let (scratch_in, scratch_out, merge) = &bufs.parallel_scratch[nid];
            for scratch in [scratch_in, scratch_out, merge] {
                if !scratch.is_empty() {
                    assert!(ptrs.insert(scratch.as_ptr() as usize));
                }
            }
        }
    }

    let frames = 8192;
    let input = vec![1.0_f32; frames];
    let mut output = vec![0.0_f32; frames];
    assert_eq!(g.process(&input, &mut output).unwrap(), frames);
    assert!(
        output.iter().all(|sample| (*sample - 5.0).abs() < 1e-6),
        "shared-input branches must sum 2x + 3x without aliasing corruption"
    );
}

#[test]
fn node_buffer_extent_overflow_is_an_error() {
    assert!(NodeBuffer::<f32>::try_new(usize::MAX, 2).is_err());
    let mut buf = NodeBuffer::<f32>::try_new(4, 2).unwrap();
    assert!(buf.ensure_capacity(usize::MAX).is_err());
}

use plugins_bridge::{create_plugin, prepare_standalone_plugin};
use sotf_host::{
    CountingAlloc, Parameter, ParameterId, ParameterValue, Plugin, PluginInfo, ProcessContext,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn make(kind: &str, frames: usize) -> Box<dyn Plugin> {
    let plugin = create_plugin(kind, 2, 48_000.0, "{}").unwrap();
    let mut plugin = prepare_standalone_plugin(plugin, frames).unwrap();
    plugin.initialize(48_000.0).unwrap();
    plugin.prepare_max_block_frames(frames).unwrap();
    plugin
}

#[test]
fn negotiated_large_blocks_match_split_callbacks_without_heap_activity() {
    for kind in ["Denoiser", "DynamicEQ"] {
        for frames in [16_384, 32_769] {
            let input: Vec<f32> = (0..frames * 2)
                .map(|i| ((i * 7919 % 104_729) as f32 / 104_729.0 - 0.5) * 0.2)
                .collect();
            let mut large = make(kind, frames);
            let mut split = make(kind, frames);
            let mut actual = vec![0.0; input.len()];
            let mut expected = vec![0.0; input.len()];
            let context = ProcessContext::new(48_000, frames);
            sotf_host::test_utils::assert_no_allocs_or_deallocs(kind, || {
                assert_eq!(
                    large.process(&input, &mut actual, &context).unwrap(),
                    frames
                );
            });
            for (source, target) in input.chunks(2 * 1024).zip(expected.chunks_mut(2 * 1024)) {
                let count = source.len() / 2;
                assert_eq!(
                    split
                        .process(source, target, &ProcessContext::new(48_000, count))
                        .unwrap(),
                    count
                );
            }
            for (index, (&a, &b)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    (a - b).abs() < 1e-5,
                    "{kind} {frames} sample {index}: {a} vs {b}"
                );
            }
        }
    }
}

struct PreparedInner(Arc<AtomicUsize>);

impl Plugin for PreparedInner {
    fn parameters(&self) -> Vec<Parameter> {
        Vec::new()
    }
    fn set_parameter(&mut self, _: ParameterId, _: ParameterValue) -> Result<(), String> {
        Err("unknown parameter".into())
    }
    fn get_parameter(&self, _: &ParameterId) -> Option<ParameterValue> {
        None
    }
    fn info(&self) -> PluginInfo {
        PluginInfo::new("test", "1", "test")
    }
    fn input_channels(&self) -> usize {
        2
    }
    fn output_channels(&self) -> usize {
        2
    }
    fn prepare_max_block_frames(&mut self, frames: usize) -> Result<(), String> {
        self.0.store(frames, Ordering::SeqCst);
        Ok(())
    }
    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        assert!(context.num_frames <= self.0.load(Ordering::SeqCst));
        output.copy_from_slice(input);
        Ok(context.num_frames)
    }
}

#[test]
fn oversampling_prepares_the_inner_chunk_at_its_own_rate() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let mut plugin = sotf_host::oversampling::AutoOversampledPlugin::new_with_max_frames(
        Box::new(PreparedInner(Arc::clone(&prepared))),
        4,
        16_384,
    )
    .unwrap();
    plugin.initialize(48_000.0).unwrap();
    plugin.prepare_max_block_frames(16_384).unwrap();
    assert_eq!(prepared.load(Ordering::SeqCst), 1024);
    let input = vec![0.1; 16_384 * 2];
    let mut output = vec![0.0; input.len()];
    sotf_host::test_utils::assert_no_allocs_or_deallocs("oversampled large block", || {
        assert_eq!(
            plugin
                .process(&input, &mut output, &ProcessContext::new(48_000, 16_384))
                .unwrap(),
            16_384
        );
    });
}

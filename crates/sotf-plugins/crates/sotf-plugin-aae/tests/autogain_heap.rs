//! Cold spatial processing is measured separately from public parameter cache rebuilds.
// Rust guideline compliant 2026-02-21
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}
struct CountingAllocator;
// SAFETY: This allocator forwards every original pointer and layout to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING.with(|active| {
            if active.get() {
                COUNTS.with(|counts| {
                    let (allocations, frees) = counts.get();
                    counts.set((allocations + 1, frees));
                });
            }
        });
        // SAFETY: The valid allocation request is forwarded unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        COUNTING.with(|active| {
            if active.get() {
                COUNTS.with(|counts| {
                    let (allocations, frees) = counts.get();
                    counts.set((allocations, frees + 1));
                });
            }
        });
        // SAFETY: The pointer and its original allocation layout are unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct StopCounting;
impl Drop for StopCounting {
    fn drop(&mut self) {
        COUNTING.with(|active| active.set(false));
    }
}
fn measure_heap<T>(operation: impl FnOnce() -> T) -> (T, (usize, usize)) {
    COUNTS.with(|counts| counts.set((0, 0)));
    COUNTING.with(|active| active.set(true));
    let guard = StopCounting;
    let value = operation();
    drop(guard);
    (value, COUNTS.with(Cell::get))
}

use sotf_plugin_aae::{AaePlugin, params::AaePluginParams};

#[test]
fn oversized_cold_process_after_control_updates_and_reset_has_no_heap_activity() {
    for rate in [48_000, 192_000] {
        for enabled in [false, true] {
            let mut plugin = AaePlugin::from_params(AaePluginParams {
                auto_gain_enabled: enabled,
                auto_gain_max_db: 12.0,
                auto_gain_smoothing_ms: 100.0,
                ..Default::default()
            })
            .unwrap();
            plugin.initialize(f64::from(rate)).unwrap();
            let frames = 32769;
            let input: Vec<_> = (0..frames)
                .flat_map(|n| {
                    let x = (std::f64::consts::TAU * 997.0 * n as f64 / f64::from(rate)).sin()
                        as f32
                        * 0.003;
                    [x, x * 0.3]
                })
                .collect();
            let mut output = vec![0.0; frames * plugin.output_channels()];

            // IDs and buffers are prepared before entering the callback thread.
            // Keep each Arc-backed ID owner alive outside the measurement guards.
            let enabled_id = ParameterId::from("auto_gain_enabled");
            let max_id = ParameterId::from("auto_gain_max_db");
            let smoothing_id = ParameterId::from("auto_gain_smoothing_ms");
            let (plugin, setter_counts) = std::thread::spawn(move || {
                let context = ProcessContext::new(rate, frames);
                let ((), heap) = measure_heap(|| {
                    for _ in 0..4 {
                        assert_eq!(
                            plugin.process(&input, &mut output, &context).unwrap(),
                            frames
                        );
                    }
                });
                assert_eq!(heap, (0, 0), "cold enabled={enabled}, rate={rate}");
                // Public setter cache work is deliberately measured separately;
                // only the immediately following audio process has a zero-heap gate.
                let ((), enabled_counts) = measure_heap(|| {
                    plugin
                        .set_parameter(enabled_id.clone(), ParameterValue::Bool(true))
                        .unwrap();
                });
                let ((), heap) = measure_heap(|| {
                    for _ in 0..4 {
                        plugin.process(&input, &mut output, &context).unwrap();
                    }
                });
                assert_eq!(heap, (0, 0), "immediately after prepared enable");
                let ((), max_counts) = measure_heap(|| {
                    plugin
                        .set_parameter(max_id.clone(), ParameterValue::Float(9.0))
                        .unwrap();
                });
                let ((), smoothing_counts) = measure_heap(|| {
                    plugin
                        .set_parameter(smoothing_id.clone(), ParameterValue::Float(250.0))
                        .unwrap();
                });
                let ((), heap) = measure_heap(|| {
                    for _ in 0..4 {
                        plugin.process(&input, &mut output, &context).unwrap();
                    }
                });
                assert_eq!(heap, (0, 0), "after max/smoothing update");

                let ((), heap) = measure_heap(|| {
                    plugin.reset();
                    for _ in 0..4 {
                        plugin.process(&input, &mut output, &context).unwrap();
                    }
                });
                assert_eq!(heap, (0, 0), "reset and new metering epoch");
                (plugin, [enabled_counts, max_counts, smoothing_counts])
            })
            .join()
            .unwrap();
            eprintln!(
                "rate={rate}, initial_enabled={enabled}, public enable/max/smoothing allocations/frees={setter_counts:?}"
            );
            drop(plugin);
        }
    }
}

#[test]
fn interrupted_extreme_fdn_room_changes_have_no_heap_activity() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        for modulation in [0.0, 1.0] {
            let mut fdn = sotf_plugin_aae::fdn::Fdn::new(rate, 1.0, 2.0, 1.5, 0.5, modulation, 0.0);
            for _ in 0..rate {
                fdn.process(0.001);
            }
            let (peak, heap) = measure_heap(|| {
                let mut peak = 0.0_f32;
                for room in [3.0, 0.2, 3.0, 0.2, 1.0] {
                    fdn.set_room_size(room, 2.0, 1.5, 0.5);
                    // Retarget halfway through the fixed 10 ms transition.
                    for _ in 0..rate / 200 {
                        for sample in fdn.process(0.001) {
                            assert!(sample.is_finite());
                            peak = peak.max(sample.abs());
                        }
                    }
                }
                for _ in 0..rate / 10 {
                    for sample in fdn.process(0.001) {
                        assert!(sample.is_finite());
                        peak = peak.max(sample.abs());
                    }
                }
                peak
            });
            assert_eq!(heap, (0, 0), "rate={rate} modulation={modulation}");
            assert!(peak > 0.0001 && peak < 1.0);
            assert!(!fdn.delay_transition_active());
        }
    }
}

#[test]
fn pending_room_admission_and_reset_have_no_heap_activity() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        for modulation in [0.0, 1.0] {
            let mut fdn = sotf_plugin_aae::fdn::Fdn::new(rate, 1.0, 2.0, 1.5, 0.5, modulation, 0.0);
            let ((), heap) = measure_heap(|| {
                fdn.set_room_size(3.0, 2.0, 1.5, 0.5);
                for _ in 0..rate / 300 {
                    fdn.process(0.001);
                }
                fdn.set_room_size(0.2, 0.6, 0.5, 1.5);
                fdn.set_room_size(2.2, 0.6, 0.5, 1.5);
                fdn.set_rt60(3.0, 0.8, 0.3);
                for _ in 0..rate / 30 {
                    fdn.process(0.001);
                }
                assert!(!fdn.delay_transition_active());
                fdn.set_room_size(0.2, 3.0, 0.8, 0.3);
                fdn.set_room_size(3.0, 3.0, 0.8, 0.3);
                fdn.reset();
                for _ in 0..rate / 30 {
                    assert_eq!(fdn.process(0.0), [0.0; 8]);
                }
                assert!(!fdn.delay_transition_active());
            });
            assert_eq!(heap, (0, 0));
        }
    }
}

#[test]
fn pending_predelay_admission_and_reset_have_no_heap_activity() {
    for rate in [44_100_u32, 48_000, 96_000, 192_000] {
        let mut plugin = AaePlugin::from_params(AaePluginParams {
            auto_gain_enabled: false,
            ..Default::default()
        })
        .unwrap();
        plugin.initialize(f64::from(rate)).unwrap();
        let id = ParameterId::from("pre_delay_ms");
        let input = vec![0.001; 1024 * 2];
        let mut output = vec![0.0; 1024 * plugin.output_channels()];
        let context = ProcessContext::new(rate, 1024);
        let ((), heap) = measure_heap(|| {
            plugin
                .set_parameter(id.clone(), ParameterValue::Float(50.0))
                .unwrap();
            plugin
                .set_parameter(id.clone(), ParameterValue::Float(0.0))
                .unwrap();
            for _ in 0..8 {
                plugin.process(&input, &mut output, &context).unwrap();
            }
            plugin
                .set_parameter(id.clone(), ParameterValue::Float(20.0))
                .unwrap();
            plugin
                .set_parameter(id.clone(), ParameterValue::Float(50.0))
                .unwrap();
            plugin.reset();
            for _ in 0..8 {
                plugin.process(&input, &mut output, &context).unwrap();
            }
        });
        assert_eq!(heap, (0, 0));
    }
}

#[test]
fn tail_metadata_and_empty_eof_have_no_heap_activity() {
    for rate in [48_000_u32, 192_000] {
        let mut p = AaePlugin::from_params(AaePluginParams::default()).unwrap();
        p.initialize(f64::from(rate)).unwrap();
        let mut output = vec![0.0; 128 * p.output_channels()];
        let input = vec![0.001; 128 * 2];
        let context = ProcessContext::new(rate, 128);
        let ((), heap) = measure_heap(|| {
            assert_eq!(p.tail_length(), sotf_host::TailLength::Finite(0));
            assert_eq!(p.tail_support(), None);
            p.begin_drain(&context).unwrap();
            assert!(p.drain(&mut output, &context).unwrap().complete);
            p.process(&input, &mut output, &context).unwrap();
            assert_eq!(p.tail_length(), sotf_host::TailLength::Infinite);
            assert_eq!(p.output_frames_envelope(usize::MAX), Some(usize::MAX));
            assert!(p.guarantees_identity_frame_geometry());
            p.reset();
            assert_eq!(p.tail_length(), sotf_host::TailLength::Finite(0));
        });
        assert_eq!(heap, (0, 0));
    }
}

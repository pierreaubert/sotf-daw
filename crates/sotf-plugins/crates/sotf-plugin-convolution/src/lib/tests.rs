use super::convolution_plugin::{
    ConvolutionPlugin, IrValidationOptions, MAX_IR_MEMORY_BYTES, try_reclaim,
};
use super::types::ConvolutionPluginParams;
use super::types::ConvolutionState;
use super::types::{ConvolutionLoadStatus, IrLoadCompletion, IrLoadResult, RetiredIrState};
use crate::misc::{FFT_BINS, FFT_SIZE, PARTITION_SIZE};
use plugins_spatial::nupc;
use realfft::RealFftPlanner;
use rustfft::num_complex::Complex;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use std::sync::Arc;

#[test]
fn reclamation_queue_failure_never_drops_on_the_caller() {
    use std::sync::Mutex;

    #[derive(Debug)]
    struct DropCounter(Arc<Mutex<Vec<String>>>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0
                .lock()
                .unwrap()
                .push(std::thread::current().name().unwrap_or("unnamed").into());
        }
    }

    const CAPACITY: usize = 8;
    let drops = Arc::new(Mutex::new(Vec::new()));
    let (primary_tx, primary_rx) = std::sync::mpsc::sync_channel(CAPACITY);
    let (fallback_tx, fallback_rx) = std::sync::mpsc::sync_channel(CAPACITY);

    for _ in 0..CAPACITY {
        try_reclaim(&primary_tx, &fallback_tx, DropCounter(Arc::clone(&drops))).unwrap();
    }
    for _ in 0..CAPACITY {
        try_reclaim(&primary_tx, &fallback_tx, DropCounter(Arc::clone(&drops))).unwrap();
    }
    let pending =
        try_reclaim(&primary_tx, &fallback_tx, DropCounter(Arc::clone(&drops))).unwrap_err();
    assert!(drops.lock().unwrap().is_empty());

    let (credit_tx, credit_rx) = std::sync::mpsc::sync_channel(0);
    let primary_worker = std::thread::Builder::new()
        .name("test-ir-primary-reclaimer".into())
        .spawn(move || {
            for index in 0..=CAPACITY {
                drop(primary_rx.recv().unwrap());
                if index == 0 {
                    credit_tx.send(()).unwrap();
                }
            }
        })
        .unwrap();
    let fallback_worker = std::thread::Builder::new()
        .name("test-ir-fallback-reclaimer".into())
        .spawn(move || {
            for _ in 0..CAPACITY {
                drop(fallback_rx.recv().unwrap());
            }
        })
        .unwrap();
    credit_rx.recv().unwrap();
    try_reclaim(&primary_tx, &fallback_tx, pending).unwrap();
    primary_worker.join().unwrap();
    fallback_worker.join().unwrap();

    let drop_threads = drops.lock().unwrap();
    assert_eq!(drop_threads.len(), CAPACITY * 2 + 1);
    assert!(drop_threads.iter().all(|name| name.contains("reclaimer")));
}

#[test]
fn disconnected_primary_uses_the_prestarted_fallback_reclaimer() {
    use std::sync::Mutex;

    #[derive(Debug)]
    struct DropCounter(Arc<Mutex<Option<String>>>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            *self.0.lock().unwrap() =
                Some(std::thread::current().name().unwrap_or("unnamed").into());
        }
    }

    let (primary_tx, primary_rx) = std::sync::mpsc::sync_channel(1);
    drop(primary_rx);
    let (fallback_tx, fallback_rx) = std::sync::mpsc::sync_channel(1);
    let dropped_on = Arc::new(Mutex::new(None));
    try_reclaim(
        &primary_tx,
        &fallback_tx,
        DropCounter(Arc::clone(&dropped_on)),
    )
    .unwrap();
    let worker = std::thread::Builder::new()
        .name("test-ir-disconnect-fallback".into())
        .spawn(move || drop(fallback_rx.recv().unwrap()))
        .unwrap();
    worker.join().unwrap();
    assert_eq!(
        dropped_on.lock().unwrap().as_deref(),
        Some("test-ir-disconnect-fallback")
    );
}

fn empty_retired_ir_state() -> RetiredIrState {
    RetiredIrState {
        state: Arc::new(None),
        nupc_engines: Vec::new(),
        fdl_flat: Vec::new(),
        fft_scratch: Vec::new(),
        upc_partial_sums: Vec::new(),
        ir_file: String::new(),
    }
}

#[test]
fn process_adoption_backpressures_and_recovers_without_realtime_ownership_work() {
    use sotf_host::assert_no_allocs;
    use std::sync::Mutex;

    const CAPACITY: usize = 8;
    let (primary_tx, primary_rx) = std::sync::mpsc::sync_channel(CAPACITY);
    let (fallback_tx, fallback_rx) = std::sync::mpsc::sync_channel(CAPACITY);
    for _ in 0..CAPACITY {
        assert!(primary_tx.try_send(empty_retired_ir_state()).is_ok());
        assert!(fallback_tx.try_send(empty_retired_ir_state()).is_ok());
    }

    let mut plugin = make_delta_ir_plugin(false, false);
    plugin.test_ir_reclaimers = Some((primary_tx.clone(), fallback_tx.clone()));
    plugin.last_output[0] = 1.0;
    let original_state = Arc::clone(&plugin.state);

    let first = make_delta_ir_result("first-ir");
    let first_state = Arc::clone(&first.state);
    plugin.desired_generation = 1;
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(first_rx);
    plugin.completion_pending = true;
    plugin.ir_load_result_keepalive = Some(first_tx.clone());
    first_tx
        .send(IrLoadCompletion {
            generation: 1,
            result: Ok(first),
        })
        .unwrap();
    drop(first_tx);

    let context = ProcessContext::new(48_000, 1);
    let mut sample = [0.0_f32];
    assert_no_allocs("Convolution saturated async adoption", || {
        plugin.process_in_place(&mut sample, &context).unwrap();
    });
    assert!(Arc::ptr_eq(&Arc::clone(&plugin.state), &first_state));
    assert!(plugin.retired_pending.is_some());
    assert_eq!(plugin.transition_remaining, 127);
    assert!(
        sample[0] > 0.9 && sample[0] < 1.0,
        "crossfade sample={}",
        sample[0]
    );
    assert_eq!(Arc::strong_count(&original_state), 2);

    let second = make_delta_ir_result("second-ir");
    let second_state = Arc::clone(&second.state);
    plugin.desired_generation = 2;
    let (second_tx, second_rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(second_rx);
    plugin.completion_pending = true;
    plugin.ir_load_result_keepalive = Some(second_tx.clone());
    second_tx
        .send(IrLoadCompletion {
            generation: 2,
            result: Ok(second),
        })
        .unwrap();
    drop(second_tx);
    assert_no_allocs("Convolution fenced adoption", || {
        plugin.process_in_place(&mut sample, &context).unwrap();
    });
    assert!(Arc::ptr_eq(&Arc::clone(&plugin.state), &first_state));
    assert!(plugin.completion_pending);

    let drop_threads = Arc::new(Mutex::new(Vec::new()));
    let (credit_tx, credit_rx) = std::sync::mpsc::channel();
    let primary_drop_threads = Arc::clone(&drop_threads);
    let primary_credit = credit_tx.clone();
    let primary_worker = std::thread::Builder::new()
        .name("test-process-primary-reclaimer".into())
        .spawn(move || {
            let mut first = true;
            while let Ok(retired) = primary_rx.recv() {
                drop(retired);
                primary_drop_threads
                    .lock()
                    .unwrap()
                    .push(std::thread::current().name().unwrap().to_string());
                if first {
                    primary_credit.send(()).unwrap();
                    first = false;
                }
            }
        })
        .unwrap();
    let fallback_drop_threads = Arc::clone(&drop_threads);
    let fallback_worker = std::thread::Builder::new()
        .name("test-process-fallback-reclaimer".into())
        .spawn(move || {
            let mut first = true;
            while let Ok(retired) = fallback_rx.recv() {
                drop(retired);
                fallback_drop_threads
                    .lock()
                    .unwrap()
                    .push(std::thread::current().name().unwrap().to_string());
                if first {
                    credit_tx.send(()).unwrap();
                    first = false;
                }
            }
        })
        .unwrap();
    credit_rx.recv().unwrap();
    credit_rx.recv().unwrap();

    assert_no_allocs("Convolution retirement recovery and adoption", || {
        plugin.process_in_place(&mut sample, &context).unwrap();
    });
    assert!(plugin.retired_pending.is_none());
    assert!(!plugin.completion_pending);
    assert!(Arc::ptr_eq(&Arc::clone(&plugin.state), &second_state));
    assert_eq!(plugin.transition_remaining, 127);

    plugin.test_ir_reclaimers = None;
    drop(primary_tx);
    drop(fallback_tx);
    primary_worker.join().unwrap();
    fallback_worker.join().unwrap();

    assert_eq!(Arc::strong_count(&original_state), 1);
    assert_eq!(Arc::strong_count(&first_state), 1);
    let threads = drop_threads.lock().unwrap();
    assert_eq!(threads.len(), CAPACITY * 2 + 2);
    assert!(threads.iter().all(|name| name.contains("reclaimer")));
}

#[test]
fn adoption_reset_is_bounded_by_stream_buffers_not_ir_length() {
    let mut plugin = ConvolutionPlugin::new(2, 48_000);
    plugin.fdl_flat = vec![Complex::new(3.0, -2.0); FFT_SIZE * 1024];
    for buffer in &mut plugin.input_buffers {
        buffer.fill(1.0);
    }
    for buffer in &mut plugin.output_ring {
        buffer.fill(1.0);
    }
    plugin.input_fill = 17;
    plugin.output_ring_available = 23;

    plugin.reset_fixed_streaming_state();

    assert_eq!(plugin.fdl_flat.len(), FFT_SIZE * 1024);
    assert_eq!(plugin.fdl_flat[0], Complex::new(3.0, -2.0));
    assert_eq!(
        plugin.fdl_flat[plugin.fdl_flat.len() - 1],
        Complex::new(3.0, -2.0)
    );
    assert_eq!(plugin.input_fill, 0);
    assert_eq!(plugin.output_ring_available, 0);
    assert!(
        plugin
            .input_buffers
            .iter()
            .flatten()
            .all(|sample| *sample == 0.0)
    );
    assert!(
        plugin
            .output_ring
            .iter()
            .flatten()
            .all(|sample| *sample == 0.0)
    );
}

#[path = "tests/finite_stream.rs"]
mod finite_stream;
#[path = "tests/misc.rs"]
mod misc;
#[path = "tests/tail_length.rs"]
mod tail_length;

#[test]
fn from_params_rebuilds_host_visible_values() {
    let params = ConvolutionPluginParams {
        ir_file: String::new(),
        mix: 0.25,
        gain_db: 6.0,
        use_nupc: true,
        zero_latency_head: true,
        head_taps: 256,
    };
    let plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
    let values = plugin.current_values();

    assert_eq!(
        values.get(&ParameterId::from("mix")),
        Some(&ParameterValue::Float(0.25))
    );
    assert_eq!(
        values.get(&ParameterId::from("gain_db")),
        Some(&ParameterValue::Float(6.0))
    );
    assert_eq!(
        values.get(&ParameterId::from("use_nupc")),
        Some(&ParameterValue::Bool(true))
    );
    assert_eq!(
        values.get(&ParameterId::from("zero_latency_head")),
        Some(&ParameterValue::Bool(true))
    );
    assert_eq!(
        values.get(&ParameterId::from("head_taps")),
        Some(&ParameterValue::Int(256))
    );
}

#[test]
fn new_uses_the_declared_nupc_default() {
    let plugin = ConvolutionPlugin::new(1, 48_000);
    assert_eq!(plugin.use_nupc, crate::params::PARAMS[3].default_bool());
}

#[test]
fn construction_rejects_every_out_of_contract_value() {
    for params in [
        ConvolutionPluginParams {
            mix: f32::NAN,
            ..ConvolutionPluginParams::default()
        },
        ConvolutionPluginParams {
            mix: -0.01,
            ..ConvolutionPluginParams::default()
        },
        ConvolutionPluginParams {
            gain_db: 20.01,
            ..ConvolutionPluginParams::default()
        },
        ConvolutionPluginParams {
            head_taps: 31,
            ..ConvolutionPluginParams::default()
        },
        ConvolutionPluginParams {
            head_taps: 513,
            ..ConvolutionPluginParams::default()
        },
    ] {
        assert!(ConvolutionPlugin::from_params(1, 48_000, params).is_err());
    }
    assert!(ConvolutionPlugin::from_params(0, 48_000, ConvolutionPluginParams::default()).is_err());
    assert!(ConvolutionPlugin::from_params(1, 0, ConvolutionPluginParams::default()).is_err());
}

#[test]
fn ir_metadata_and_memory_limits_are_enforced_before_planning() {
    assert!(ConvolutionPlugin::validate_ir_limits(&[vec![1.0]], 0, 48_000, 2, true).is_err());
    assert!(ConvolutionPlugin::validate_ir_limits(&[], 48_000, 48_000, 2, true).is_err());
    let too_many_channels = vec![vec![1.0]; 33];
    assert!(
        ConvolutionPlugin::validate_ir_limits(&too_many_channels, 48_000, 48_000, 2, true).is_err()
    );
    let too_long = vec![vec![0.0; 48_000 * 30 + 1]];
    assert!(ConvolutionPlugin::validate_ir_limits(&too_long, 48_000, 48_000, 2, false).is_err());
    let large_but_duration_valid = vec![vec![0.0; 48_000 * 30]];
    assert!(
        ConvolutionPlugin::validate_ir_limits(
            &large_but_duration_valid,
            48_000,
            48_000,
            128,
            true,
        )
        .is_err(),
        "channel-expanded NUPC state must respect the memory budget"
    );
}

#[test]
fn true_stereo_validation_checks_matrix_shape_and_four_engine_budget() {
    let short_four_path_ir = vec![vec![0.0; 4]; 4];
    let options = |target_sample_rate, output_channels| IrValidationOptions {
        target_sample_rate,
        output_channels,
        use_nupc: true,
        true_stereo: true,
        zero_latency_head: false,
        head_taps: 0,
    };
    assert!(
        ConvolutionPlugin::validate_ir_limits_for_routing(
            &short_four_path_ir,
            48_000,
            options(48_000.0, 2),
        )
        .is_ok()
    );
    assert!(
        ConvolutionPlugin::validate_ir_limits_for_routing(
            &short_four_path_ir,
            48_000,
            options(48_000.0, 1),
        )
        .is_err()
    );
    assert!(
        ConvolutionPlugin::validate_ir_limits_for_routing(
            &short_four_path_ir[..2],
            48_000,
            options(48_000.0, 2),
        )
        .is_err()
    );

    // The bound is based on actual NUPC partition geometry and every path's
    // prepared spectra/FDL/work buffers, not a fixed f32-per-sample multiplier.
    let exact_paths = [2049; 4];
    let exact_estimate =
        ConvolutionPlugin::estimated_true_stereo_backend_bytes(&exact_paths, true, false, 0);
    let min_spectra_and_fdl = exact_paths
        .iter()
        .map(|&length| {
            nupc::plan_partitions(length, PARTITION_SIZE)
                .iter()
                .map(|spec| spec.count * spec.fft_size * std::mem::size_of::<Complex<f32>>() * 2)
                .sum::<usize>()
        })
        .sum::<usize>();
    assert!(exact_estimate >= min_spectra_and_fdl);
    assert!(exact_estimate > exact_paths.iter().sum::<usize>() * 32);
    assert_eq!(
        ConvolutionPlugin::estimated_true_stereo_backend_bytes(&[usize::MAX; 4], true, false, 0),
        usize::MAX
    );

    // Find the highest equal source-path length that fits after 8x conversion.
    // Vectors remain small enough for this boundary test; the actual FFT plans
    // are counted only in the prepared plugin, not constructed here.
    let mut low = 1_usize;
    let mut high = 1_440_000_usize;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let target_frames = mid * 8;
        let estimate = ConvolutionPlugin::estimated_true_stereo_backend_bytes(
            &[target_frames; 4],
            true,
            false,
            0,
        );
        if estimate <= MAX_IR_MEMORY_BYTES {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let ir = vec![vec![0.0; low]; 4];
    assert!(
        ConvolutionPlugin::validate_ir_limits_for_routing(&ir, 48_000, options(384_000.0, 2),)
            .is_ok()
    );
    let mut over_budget = ir;
    for path in &mut over_budget {
        path.push(0.0);
    }
    assert!(
        ConvolutionPlugin::validate_ir_limits_for_routing(
            &over_budget,
            48_000,
            options(384_000.0, 2),
        )
        .is_err()
    );
}

#[test]
fn upc_automation_envelope_is_captured_at_input_time() {
    let mut plugin = make_delta_ir_plugin(false, false);
    plugin.mix.reset(1.0);
    let mut first = vec![0.25; 100];
    plugin
        .process_in_place(&mut first, &ProcessContext::new(48_000, 100))
        .unwrap();
    plugin
        .parametric_set_parameter(ParameterId::from("mix"), ParameterValue::Float(0.0))
        .unwrap();
    let mut rest = vec![0.25; PARTITION_SIZE - 100];
    plugin
        .process_in_place(
            &mut rest,
            &ProcessContext::new(48_000, PARTITION_SIZE - 100),
        )
        .unwrap();
    assert_eq!(plugin.mix_envelope[99], 1.0);
    assert!(plugin.mix_envelope[100] < 1.0);
    assert!(plugin.mix_envelope[100] > plugin.mix_envelope[PARTITION_SIZE - 1]);
}

#[test]
fn stale_and_failed_async_generations_never_replace_last_known_good() {
    use sotf_host::assert_no_allocs;

    let mut plugin = make_delta_ir_plugin(false, false);
    let original_state = Arc::clone(&plugin.state);
    plugin.desired_generation = 7;
    plugin.load_status.store(
        ConvolutionLoadStatus::Loading as u8,
        std::sync::atomic::Ordering::Release,
    );
    let (tx, rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(rx);
    plugin.completion_pending = true;
    plugin.ir_load_result_keepalive = Some(tx.clone());
    tx.send(IrLoadCompletion {
        generation: 6,
        result: Err("stale failure".into()),
    })
    .unwrap();
    drop(tx);
    let mut block = vec![0.0; 16];
    let context = ProcessContext::new(48_000, 16);
    assert_no_allocs("Convolution stale failed completion", || {
        plugin.process_in_place(&mut block, &context).unwrap();
    });
    assert!(Arc::ptr_eq(&original_state, &Arc::clone(&plugin.state)));

    let (tx, rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(rx);
    plugin.completion_pending = true;
    plugin.ir_load_result_keepalive = Some(tx.clone());
    tx.send(IrLoadCompletion {
        generation: 7,
        result: Err("decode failed".into()),
    })
    .unwrap();
    drop(tx);
    assert_no_allocs("Convolution current failed completion", || {
        plugin.process_in_place(&mut block, &context).unwrap();
    });
    assert_eq!(plugin.load_status(), ConvolutionLoadStatus::Failed);
    assert!(Arc::ptr_eq(&original_state, &Arc::clone(&plugin.state)));
}

#[test]
fn clear_transition_has_a_bounded_sample_discontinuity() {
    let mut plugin = make_delta_ir_plugin(false, false);
    plugin.last_output[0] = 1.0;
    plugin
        .parametric_set_parameter(
            ParameterId::from("ir_file"),
            ParameterValue::String(String::new()),
        )
        .unwrap();
    let mut block = vec![0.0; 128];
    plugin
        .process_in_place(&mut block, &ProcessContext::new(48_000, 128))
        .unwrap();
    let mut previous = 1.0;
    for sample in block {
        assert!(
            (sample - previous).abs() <= 1.0 / 128.0 + 1e-6,
            "transition jumped from {previous} to {sample}"
        );
        previous = sample;
    }
    assert!(previous.abs() < 1e-6);
}

#[test]
fn clearing_ir_cancels_pending_async_result() {
    let mut plugin = ConvolutionPlugin::new(1, 48_000);
    let (_tx, rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(rx);
    plugin.completion_pending = true;

    plugin
        .parametric_set_parameter(
            ParameterId::from("ir_file"),
            ParameterValue::String(String::new()),
        )
        .unwrap();

    assert!(!plugin.completion_pending);
    assert!(Arc::clone(&plugin.state).is_none());
}

#[test]
fn test_from_params_propagates_ir_load_errors() {
    let params = ConvolutionPluginParams {
        ir_file: "/definitely/missing/sotf-test-ir.wav".to_string(),
        mix: 1.0,
        gain_db: 0.0,
        use_nupc: true,
        zero_latency_head: false,
        head_taps: 128,
    };
    assert!(ConvolutionPlugin::from_params(1, 48000, params).is_err());
}

#[test]
fn test_ir_file_parameter_reports_load_errors() {
    let mut plugin = ConvolutionPlugin::new(1, 48000);
    let err = plugin
        .parametric_set_parameter(
            ParameterId::from("ir_file"),
            ParameterValue::String("/definitely/missing/sotf-test-ir.wav".to_string()),
        )
        .unwrap_err();
    assert!(err.contains("IO:"), "unexpected error: {err}");
    assert!(Arc::clone(&plugin.state).is_none());
}

#[test]
fn uniform_partitioned_convolution_reports_partition_latency() {
    let plugin = ConvolutionPlugin::new(1, 48_000);
    assert_eq!(plugin.latency_samples(), PARTITION_SIZE);
}

fn resampled_delta(
    source_rate: u32,
    target_rate: u32,
    source_len: usize,
    source_index: usize,
) -> Vec<f32> {
    let mut ir = vec![0.0_f32; source_len];
    ir[source_index] = 1.0;
    ConvolutionPlugin::resample_ir(&[ir], source_rate, target_rate)
        .expect("delta IR should resample")
        .into_iter()
        .next()
        .expect("one-channel resampling should return one channel")
}

#[test]
fn resampled_ir_delta_at_start_has_no_rubato_startup_delay() {
    for (source_rate, target_rate) in [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000)] {
        let output = resampled_delta(source_rate, target_rate, 4097, 0);
        assert_eq!(
            output.len(),
            (4097.0 * f64::from(target_rate) / f64::from(source_rate)).ceil() as usize,
            "resampled clip length must be rounded from the source clip length"
        );
        let start_peak = output[..output.len().min(32)]
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .map(|(index, sample)| (index, sample.abs()))
            .expect("resampled output must not be empty");
        assert!(
            start_peak.1 > 0.1 && start_peak.0 < 16,
            "start impulse must remain near the start after delay compensation: rate {source_rate}->{target_rate}, peak={start_peak:?}"
        );
    }
}

#[test]
fn resampled_ir_delta_at_tail_preserves_the_last_response() {
    for (source_rate, target_rate) in [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000)] {
        let source_len = 4097;
        let output = resampled_delta(source_rate, target_rate, source_len, source_len - 1);
        let expected_index =
            ((source_len - 1) as f64 * f64::from(target_rate) / f64::from(source_rate)).round() as usize;
        let search_start = expected_index.saturating_sub(8);
        let search_end = (expected_index + 9).min(output.len());
        let local_peak = output[search_start..search_end]
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .map(|(offset, sample)| (search_start + offset, sample.abs()))
            .expect("tail response must be retained in the output clip");

        assert!(
            local_peak.1 > 0.05,
            "tail impulse response was truncated during resampling: rate {source_rate}->{target_rate}, expected={expected_index}, peak={local_peak:?}, output_len={} ",
            output.len()
        );
        assert!(
            output[expected_index.min(output.len() - 1)].abs() > 0.01 || local_peak.1 > 0.2,
            "tail response should remain centered near its nominal target position: rate {source_rate}->{target_rate}, expected={expected_index}, peak={local_peak:?}"
        );
    }
}

#[test]
fn fractional_host_rate_ir_keeps_duration_channels_and_impulse_origin() {
    let source_rate = 48_000;
    let target_rate = 12_345.678;
    let source_len = 4_097;
    let mut left = vec![0.0_f32; source_len];
    let mut right = vec![0.0_f32; source_len];
    left[0] = 1.0;
    right[source_len - 1] = 1.0;
    let output = ConvolutionPlugin::resample_ir(&[left, right], source_rate, target_rate).unwrap();
    let expected_len = (source_len as f64 * target_rate / f64::from(source_rate)).ceil() as usize;
    assert_eq!(output.len(), 2);
    assert_eq!(output[0].len(), expected_len);
    assert_eq!(output[1].len(), expected_len);
    let first_peak = output[0]
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| left.abs().total_cmp(&right.abs()))
        .map(|(index, sample)| (index, sample.abs()))
        .unwrap();
    assert!(
        first_peak.0 < 16 && first_peak.1 > 0.1,
        "front IR peak={first_peak:?}, first 24 samples={:?}, output_len={}",
        &output[0][..24.min(output[0].len())],
        output[0].len()
    );
    let last_expected =
        ((source_len - 1) as f64 * target_rate / f64::from(source_rate)).round() as usize;
    let tail = &output[1][last_expected.saturating_sub(8)..(last_expected + 9).min(expected_len)];
    assert!(tail.iter().any(|sample| sample.abs() > 0.05));
}

#[test]
fn fractional_ir_resampling_rejects_unbounded_temporary_output_before_allocation() {
    let error = ConvolutionPlugin::resample_ir(&[vec![1.0]], 1, 1_000_000_000_000.5).unwrap_err();
    assert!(error.contains("temporary output memory limit"), "{error}");
}

#[test]
fn configured_zero_latency_head_is_stable_before_runtime_ir_load() {
    let params = ConvolutionPluginParams {
        ir_file: String::new(),
        mix: 1.0,
        gain_db: 0.0,
        use_nupc: true,
        zero_latency_head: true,
        head_taps: 128,
    };
    let mut plugin = ConvolutionPlugin::from_params(1, 48_000, params).unwrap();
    assert!(plugin.nupc_engines.is_empty());
    let latency_before_load = plugin.latency_samples();

    plugin.nupc_engines = vec![nupc::NupcEngine::new_with_head(&[1.0], PARTITION_SIZE, 128)];
    assert_eq!(latency_before_load, 0);
    assert_eq!(plugin.latency_samples(), latency_before_load);
}

fn make_delta_ir_plugin(use_nupc: bool, zero_latency_head: bool) -> ConvolutionPlugin {
    let mut plugin = ConvolutionPlugin::new(1, 48_000);
    plugin.max_ir_frames = 1;
    let mut planner = RealFftPlanner::<f32>::new();
    let fft_forward = planner.plan_fft_forward(FFT_SIZE);
    let fft_inverse = planner.plan_fft_inverse(FFT_SIZE);
    let mut partition = vec![Complex::new(0.0, 0.0); FFT_BINS];
    let mut impulse = vec![0.0; FFT_SIZE];
    impulse[0] = 1.0;
    fft_forward.process(&mut impulse, &mut partition).unwrap();
    let scratch_len = fft_forward
        .get_scratch_len()
        .max(fft_inverse.get_scratch_len());
    plugin.ir_runtime.state = Arc::new(Some(ConvolutionState {
        partitions: vec![vec![partition]],
        num_partitions: 1,
        ir_channels: 1,
        fft_forward: Some(fft_forward),
        fft_inverse: Some(fft_inverse),
    }));
    plugin.fdl_flat = vec![Complex::new(0.0, 0.0); FFT_BINS];
    plugin.fft_scratch = vec![Complex::new(0.0, 0.0); scratch_len];
    plugin.use_nupc = use_nupc;
    plugin.zero_latency_head = zero_latency_head;
    if use_nupc {
        plugin.nupc_engines = vec![if zero_latency_head {
            nupc::NupcEngine::new_with_head(&[1.0], PARTITION_SIZE, 128)
        } else {
            nupc::NupcEngine::new(&[1.0], PARTITION_SIZE)
        }];
    }
    plugin
}

fn make_delta_ir_result(ir_file: &str) -> IrLoadResult {
    let mut planner = RealFftPlanner::<f32>::new();
    let fft_forward = planner.plan_fft_forward(FFT_SIZE);
    let fft_inverse = planner.plan_fft_inverse(FFT_SIZE);
    let mut partition = vec![Complex::new(0.0, 0.0); FFT_BINS];
    let mut impulse = vec![0.0; FFT_SIZE];
    impulse[0] = 1.0;
    fft_forward.process(&mut impulse, &mut partition).unwrap();
    let scratch_len = fft_forward
        .get_scratch_len()
        .max(fft_inverse.get_scratch_len());
    IrLoadResult {
        max_ir_frames: 1,
        state: Arc::new(Some(ConvolutionState {
            partitions: vec![vec![partition]],
            num_partitions: 1,
            ir_channels: 1,
            fft_forward: Some(fft_forward),
            fft_inverse: Some(fft_inverse),
        })),
        nupc_engines: Vec::new(),
        fdl_flat: vec![Complex::new(0.0, 0.0); FFT_BINS],
        fdl_head: 0,
        fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
        upc_partial_sums: Vec::new(),
        ir_file: ir_file.into(),
    }
}

fn processed_delta_peak(mut plugin: ConvolutionPlugin, mix: f32) -> (usize, f32) {
    plugin.mix_value = mix;
    plugin.mix.reset(mix);
    plugin.gain_linear.reset(1.0);
    let mut signal = vec![0.0f32; PARTITION_SIZE * 3];
    signal[0] = 1.0;
    for block in signal.chunks_mut(127) {
        plugin
            .process_in_place(block, &ProcessContext::new(48_000, block.len()))
            .unwrap();
    }
    signal
        .iter()
        .copied()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .unwrap()
}

#[test]
fn convolution_delta_positions_match_reported_latency() {
    for (use_nupc, zero_latency_head) in [(false, false), (true, false), (true, true)] {
        let plugin = make_delta_ir_plugin(use_nupc, zero_latency_head);
        let latency = plugin.latency_samples();
        assert_eq!(
            processed_delta_peak(plugin, 1.0).0,
            latency,
            "use_nupc={use_nupc}, zero_latency_head={zero_latency_head}"
        );
    }
}

#[test]
fn nupc_partial_mix_delays_dry_to_the_wet_path() {
    let plugin = make_delta_ir_plugin(true, false);
    let latency = plugin.latency_samples();
    let (peak_index, peak) = processed_delta_peak(plugin, 0.5);
    assert_eq!(peak_index, latency);
    assert!(
        (peak - 1.0).abs() < 1e-4,
        "aligned dry and wet impulses should sum to unity, got {peak}"
    );
}

#[test]
fn runtime_structural_change_cannot_desynchronize_latency_from_loaded_engine() {
    let mut plugin = make_delta_ir_plugin(true, false);
    let latency = plugin.latency_samples();
    let error = plugin
        .parametric_set_parameter(
            ParameterId::from("zero_latency_head"),
            ParameterValue::Bool(true),
        )
        .unwrap_err();
    assert!(error.contains("structural"), "unexpected error: {error}");
    assert_eq!(plugin.latency_samples(), latency);
    assert_eq!(processed_delta_peak(plugin, 1.0).0, latency);
}

#[test]
fn ir_loader_does_not_hold_receiver_lock_while_building_ir_state() {
    let source = include_str!("convolution_plugin.rs");
    assert!(
        source.contains("let req = match rx.lock().unwrap().recv()"),
        "IR loader workers should hold the receiver mutex only while taking a request"
    );
    assert!(
        !source.contains("while let Ok(req) = rx.lock().unwrap().recv()"),
        "IR loader must not hold the receiver mutex while build_ir_state runs"
    );
}

#[test]
fn test_set_parameter_long_ir_loads_without_process_allocations() {
    use sotf_host::assert_no_allocs;
    use std::io::Write;

    fn write_silence_wav(
        path: &std::path::Path,
        frames: usize,
        channels: u16,
        sample_rate: u32,
    ) -> std::io::Result<()> {
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
        let block_align = channels * bits_per_sample / 8;
        let data_len = (frames * channels as usize * (bits_per_sample as usize / 8)) as u32;
        let riff_len = 36 + data_len;

        let mut file = std::fs::File::create(path)?;
        file.write_all(b"RIFF")?;
        file.write_all(&riff_len.to_le_bytes())?;
        file.write_all(b"WAVE")?;
        file.write_all(b"fmt ")?;
        file.write_all(&16u32.to_le_bytes())?;
        file.write_all(&1u16.to_le_bytes())?;
        file.write_all(&channels.to_le_bytes())?;
        file.write_all(&sample_rate.to_le_bytes())?;
        file.write_all(&byte_rate.to_le_bytes())?;
        file.write_all(&block_align.to_le_bytes())?;
        file.write_all(&bits_per_sample.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&data_len.to_le_bytes())?;
        for _ in 0..frames * channels as usize {
            file.write_all(&0i16.to_le_bytes())?;
        }
        Ok(())
    }

    let tmp_dir = std::env::temp_dir().join("sotf_convolution_long_ir_test");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let ir_path = tmp_dir.join("long_ir.wav");

    // 8192 samples = 8 partitions, triggering the parallel convolution path.
    write_silence_wav(&ir_path, 8192, 1, 48000).unwrap();

    let mut plugin = ConvolutionPlugin::new(1, 48000);
    plugin
        .parametric_set_parameter(
            ParameterId::from("ir_file"),
            ParameterValue::String(ir_path.to_string_lossy().into_owned()),
        )
        .unwrap();

    let mut buffer = vec![0.0f32; 1024];
    let ctx = ProcessContext::new(48000, 1024);

    // Warm up and wait for the background IR load to complete.
    for _ in 0..200 {
        plugin.process_in_place(&mut buffer, &ctx).unwrap();
        if !plugin.completion_pending {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!plugin.completion_pending, "IR load should complete");

    let replacement = ConvolutionPlugin::build_ir_state(
        ir_path.to_str().unwrap(),
        1,
        48_000,
        plugin.use_nupc,
        plugin.zero_latency_head,
        plugin.head_taps,
    )
    .unwrap();
    plugin.desired_generation += 1;
    let generation = plugin.desired_generation;
    let (tx, rx) = std::sync::mpsc::channel();
    plugin.ir_load_result_rx = Some(rx);
    plugin.completion_pending = true;
    tx.send(IrLoadCompletion {
        generation,
        result: Ok(replacement),
    })
    .unwrap();
    assert_no_allocs("ConvolutionPlugin async install/retire", || {
        plugin.process_in_place(&mut buffer, &ctx).unwrap();
    });

    assert_no_allocs("ConvolutionPlugin::process_in_place long IR", || {
        for _ in 0..100 {
            plugin.process_in_place(&mut buffer, &ctx).unwrap();
        }
    });

    std::fs::remove_file(&ir_path).ok();
}

#[test]
fn host_delivers_thirty_second_192khz_ir_with_pending_replacement_beyond_4096_calls() {
    use sotf_host::plugin::TailLength;
    use sotf_host::{DawHost, ParametricInPlacePluginAdapter};
    const RATE: u32 = 192_000;
    const IR_FRAMES: usize = 30 * RATE as usize;
    let mut ir = vec![0.0; IR_FRAMES];
    ir[0] = 0.25;
    ir[IR_FRAMES / 2] = -0.125;
    ir[IR_FRAMES - 1] = 0.5;
    // Actual prepared NUPC kernel, including its final nonzero partition. No
    // wall-clock worker sleeps or fake declared tail stand in for retained DSP.
    let mut plugin = make_delta_ir_plugin(true, false);
    plugin.nupc_engines = vec![nupc::NupcEngine::new(&ir, PARTITION_SIZE)];
    plugin.max_ir_frames = IR_FRAMES;
    plugin.initialize(f64::from(RATE)).unwrap();
    let latency = plugin.latency_samples();
    let mut first = [1.0];
    plugin
        .process_in_place(&mut first, &ProcessContext::new(RATE, 1))
        .unwrap();
    assert_eq!(first, [0.0]);
    let expected_tail = latency + IR_FRAMES - 1;
    let bound = plugin.drain_call_bound().unwrap().get();
    assert_eq!(bound, expected_tail.div_ceil(PARTITION_SIZE) as u64);
    assert!(bound > 4096);

    // Completion is already ready, but EOS must keep the active long kernel.
    let (sender, receiver) = std::sync::mpsc::channel();
    plugin.desired_generation += 1;
    sender
        .send(IrLoadCompletion {
            generation: plugin.desired_generation,
            result: Ok(make_delta_ir_result("pending-short-replacement")),
        })
        .unwrap();
    plugin.ir_load_result_rx = Some(receiver);
    plugin.ir_load_result_keepalive = Some(sender);
    plugin.completion_pending = true;
    assert_eq!(plugin.tail_length(), TailLength::Unknown);
    assert_eq!(plugin.drain_call_bound().unwrap().get(), bound);

    let mut host = DawHost::new(1, RATE);
    host.add_plugin(Box::new(ParametricInPlacePluginAdapter::new(plugin)))
        .unwrap();
    host.build().unwrap();
    let mut output = vec![0.0; host.drain_output_frames_max()];
    let mut emitted = 0;
    let mut calls = 0;
    loop {
        let result = host.drain(&mut output).unwrap();
        calls += 1;
        for (offset, &actual) in output[..result.frames].iter().enumerate() {
            let source = (1 + emitted + offset).checked_sub(latency);
            let expected = source
                .and_then(|index| ir.get(index))
                .copied()
                .unwrap_or(0.0);
            assert!(
                (actual - expected).abs() < 2.0e-5,
                "frame={} actual={actual} expected={expected}",
                1 + emitted + offset
            );
        }
        emitted += result.frames;
        if result.complete {
            break;
        }
        assert!(calls < bound);
    }
    assert_eq!(calls, bound);
    assert_eq!(emitted, expected_tail);
    assert!(host.drain(&mut []).unwrap().complete);
}

#[test]
#[ignore = "release IR publication measurement; run with sotf-host/qa --ignored --nocapture"]
fn audit_transition_timing() {
    use std::time::Instant;
    for case in ["first", "repeated", "stale", "retirement_full"] {
        let mut plugin = make_delta_ir_plugin(false, false);
        let (primary_tx, primary_rx) = std::sync::mpsc::sync_channel(8);
        let (fallback_tx, fallback_rx) = std::sync::mpsc::sync_channel(8);
        if case == "retirement_full" {
            for _ in 0..8 {
                primary_tx.try_send(empty_retired_ir_state()).unwrap();
                fallback_tx.try_send(empty_retired_ir_state()).unwrap();
            }
        }
        plugin.test_ir_reclaimers = Some((primary_tx, fallback_tx));
        let iterations = if case == "first" { 1 } else { 10000 };
        let frames = PARTITION_SIZE;
        let mut buffer = vec![0.1; frames];
        let context = ProcessContext::new(48_000, frames);
        let mut times = Vec::with_capacity(iterations);
        for iteration in 0..iterations {
            let generation = iteration as u64 + 1;
            plugin.desired_generation = generation + u64::from(case == "stale");
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(IrLoadCompletion {
                generation,
                result: Ok(make_delta_ir_result("synthetic-delta")),
            })
            .unwrap();
            plugin.ir_load_result_rx = Some(rx);
            plugin.ir_load_result_keepalive = Some(tx);
            plugin.completion_pending = true;
            buffer.fill(0.1);
            let start = Instant::now();
            let counts = sotf_host::test_utils::measure_heap_activity(|| {
                plugin.process_in_place(&mut buffer, &context).unwrap();
            });
            times.push(start.elapsed().as_nanos() as u64);
            assert_eq!(counts, (0, 0));
            assert!(buffer.iter().all(|x| x.is_finite()));
            if case != "retirement_full" {
                while primary_rx.try_recv().is_ok() {}
                while fallback_rx.try_recv().is_ok() {}
            }
        }
        times.sort_unstable();
        let p = |n: usize| times[((times.len() - 1) * n).div_ceil(1000)];
        println!(
            "{}",
            serde_json::json!({"plugin":"convolution", "case":case, "rate":48000,
            "frames":frames, "fft":FFT_SIZE, "ir_frames":1, "callbacks":iterations,
            "p50_ns":p(500), "p95_ns":p(950), "p99_ns":p(990), "p999_ns":p(999),
            "max_ns":times.last(), "allocations":0, "frees":0})
        );
    }
}

#[test]
fn two_tier_selection_preserves_small_ir_and_admission_guard() {
    assert!(!ConvolutionPlugin::two_tier_fits_upc_budget(1, 12));
    assert!(!ConvolutionPlugin::two_tier_fits_upc_budget(8192, 12));
    assert!(!ConvolutionPlugin::two_tier_fits_upc_budget(usize::MAX, 12));
    assert!(!ConvolutionPlugin::two_tier_fits_upc_budget(2_288_640, 0));
    assert!(ConvolutionPlugin::two_tier_fits_upc_budget(2_288_640, 12));
}

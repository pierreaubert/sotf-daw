// Property-based tests for sotf-plugin-analog-common

use proptest::prelude::*;
use sotf_plugin_analog_common::{AnalogColorStage, MODEL_NAMES};

fn model_id_strategy() -> impl Strategy<Value = u32> {
    0..MODEL_NAMES.len() as u32
}

fn sine_block(amplitude: f32, freq_hz: f32, frames: usize, channels: usize) -> Vec<f32> {
    let mut buf = vec![0.0_f32; frames * channels];
    for frame in 0..frames {
        let s = amplitude * (frame as f32 * freq_hz * std::f32::consts::TAU / 48_000.0).sin();
        for ch in 0..channels {
            buf[frame * channels + ch] = s;
        }
    }
    buf
}

fn build_stage(
    channels: usize,
    model_id: u32,
    drive_db: f32,
    color: f32,
    character: f32,
    trim_db: f32,
) -> AnalogColorStage {
    let mut stage = AnalogColorStage::new(channels);
    stage.set_model_id(model_id).unwrap();
    stage.set_drive_db(drive_db).unwrap();
    stage.set_color(color).unwrap();
    stage.set_character(character).unwrap();
    stage.set_output_trim_db(trim_db).unwrap();
    stage.prepare(48_000, 512).unwrap();
    stage.reset();
    stage
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn process_finite_output_all_models(
        model_id in model_id_strategy(),
        drive_db in -60.0f32..36.0f32,
        color in 0.0f32..1.0f32,
        character in 0.0f32..1.0f32,
        trim_db in -24.0f32..24.0f32,
        amplitude in -1.0f32..1.0f32,
        freq_hz in 60.0f32..8000.0f32,
    ) {
        let mut stage = build_stage(2, model_id, drive_db, color, character, trim_db);
        let frames = 256;
        let mut buf = sine_block(amplitude, freq_hz, frames, 2);
        stage.process_interleaved(&mut buf, frames).unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "model {} produced non-finite output",
            model_id
        );
    }

    #[test]
    fn zero_color_is_transparent(
        model_id in model_id_strategy(),
        drive_db in -30.0f32..24.0f32,
        character in 0.0f32..1.0f32,
        trim_db in -18.0f32..18.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let mut stage = build_stage(2, model_id, drive_db, 0.0, character, trim_db);
        let frames = 256;
        let input = sine_block(amplitude, 440.0, frames, 2);
        let mut output = input.clone();
        stage.process_interleaved(&mut output, frames).unwrap();

        let max_err = input
            .iter()
            .zip(&output)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        prop_assert!(
            max_err < 1e-4,
            "model {} leaked color at color=0: max_err={}",
            model_id,
            max_err
        );
    }

    #[test]
    fn silence_in_bounded_noise_floor_out(
        model_id in model_id_strategy(),
        drive_db in -60.0f32..36.0f32,
        color in 0.0f32..1.0f32,
        character in 0.0f32..1.0f32,
        trim_db in -24.0f32..0.0f32,
    ) {
        let mut stage = build_stage(2, model_id, drive_db, color, character, trim_db);
        let frames = 256;
        let mut buf = vec![0.0_f32; frames * 2];
        stage.process_interleaved(&mut buf, frames).unwrap();

        let max_abs = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        prop_assert!(
            buf.iter().all(|s| s.is_finite()) && max_abs <= 1.0,
            "model {} produced unbounded output for silence: max_abs={}",
            model_id,
            max_abs
        );

        // At zero color, silence must remain exact zero regardless of drive/trim.
        let mut dry_stage = build_stage(2, model_id, drive_db, 0.0, character, trim_db);
        let mut dry_buf = vec![0.0_f32; frames * 2];
        dry_stage.process_interleaved(&mut dry_buf, frames).unwrap();
        prop_assert!(
            dry_buf.iter().all(|&s| s == 0.0),
            "model {} leaked non-zero samples on silence at color=0",
            model_id
        );
    }

    #[test]
    fn reset_determinism(
        model_id in model_id_strategy(),
        drive_db in -24.0f32..24.0f32,
        color in 0.0f32..1.0f32,
        character in 0.0f32..1.0f32,
        trim_db in -12.0f32..12.0f32,
        amplitude in 0.05f32..0.9f32,
    ) {
        let mut stage = build_stage(1, model_id, drive_db, color, character, trim_db);
        let frames = 256;
        let input = sine_block(amplitude, 1000.0, frames, 1);

        let mut first = input.clone();
        stage.process_interleaved(&mut first, frames).unwrap();

        stage.reset();
        let mut second = input;
        stage.process_interleaved(&mut second, frames).unwrap();

        prop_assert_eq!(
            first,
            second,
            "model {} not deterministic after reset()",
            model_id
        );
    }

    #[test]
    fn chunked_processing_matches_single_block(
        model_id in model_id_strategy(),
        drive_db in -18.0f32..18.0f32,
        color in 0.0f32..1.0f32,
        character in 0.0f32..1.0f32,
        amplitude in 0.05f32..0.8f32,
    ) {
        let mut chunked_stage = AnalogColorStage::new(1);
        chunked_stage.prepare(48_000, 64).unwrap();
        chunked_stage.set_model_id(model_id).unwrap();
        chunked_stage.set_drive_db(drive_db).unwrap();
        chunked_stage.set_color(color).unwrap();
        chunked_stage.set_character(character).unwrap();

        let mut single_stage = AnalogColorStage::new(1);
        single_stage.prepare(48_000, 256).unwrap();
        single_stage.set_model_id(model_id).unwrap();
        single_stage.set_drive_db(drive_db).unwrap();
        single_stage.set_color(color).unwrap();
        single_stage.set_character(character).unwrap();

        let input = sine_block(amplitude, 440.0, 256, 1);
        let mut out_chunked = input.clone();
        let mut out_single = input;

        chunked_stage.process_interleaved(&mut out_chunked, 256).unwrap();
        single_stage.process_interleaved(&mut out_single, 256).unwrap();

        let max_err = out_chunked
            .iter()
            .zip(&out_single)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        prop_assert!(
            max_err < 1e-5,
            "chunked processing diverged from single block for model {}: max_err={}",
            model_id,
            max_err
        );
    }

    #[test]
    fn non_finite_and_invalid_controls_rejected(model_id in model_id_strategy()) {
        let mut stage = build_stage(1, model_id, 0.0, 0.5, 0.5, 0.0);

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            prop_assert!(stage.set_drive_db(bad).is_err());
            prop_assert!(stage.set_color(bad).is_err());
            prop_assert!(stage.set_character(bad).is_err());
            prop_assert!(stage.set_output_trim_db(bad).is_err());
        }
        prop_assert!(stage.set_model_id(MODEL_NAMES.len() as u32 + 10).is_err());
        prop_assert_eq!(stage.model_id(), model_id);

        let mut buf = sine_block(0.5, 440.0, 128, 1);
        stage.process_interleaved(&mut buf, 128).unwrap();
        prop_assert!(buf.iter().all(|s| s.is_finite()));
    }
}

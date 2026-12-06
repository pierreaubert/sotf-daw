use sotf_plugin_analog_common::{AnalogColorStage, MODEL_NAMES};

#[test]
fn control_thread_model_swaps_report_boundary_step() {
    for target in 1..MODEL_NAMES.len() as u32 {
        let mut stage = AnalogColorStage::new(1);
        stage.set_drive_db(24.0).unwrap();
        stage.set_color(1.0).unwrap();
        stage.prepare(48_000, 4096).unwrap();
        let mut warm = vec![0.25; 4096];
        stage.process_interleaved(&mut warm, 4096).unwrap();
        stage.set_model_id(target).unwrap();
        let mut after = [0.25];
        stage.process_interleaved(&mut after, 1).unwrap();
        println!(
            "Harmonics -> {} boundary step={}",
            MODEL_NAMES[target as usize],
            (after[0] - warm[4095]).abs()
        );
        assert!(after[0].is_finite());
    }
}

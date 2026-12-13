use super::super::validate::validate_gapless_source_compatible;
use hound::{WavSpec, WavWriter};
use tempfile::NamedTempFile;

fn create_test_wav_with_channels(channels: u16) -> NamedTempFile {
    let spec = WavSpec {
        channels,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let temp_file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    let mut writer = WavWriter::create(temp_file.path(), spec).unwrap();
    for _ in 0..128 {
        for _ in 0..channels {
            writer.write_sample(0i16).unwrap();
        }
    }
    writer.finalize().unwrap();
    temp_file
}

#[test]
fn validate_gapless_source_rejects_channel_mismatch() {
    let stereo = create_test_wav_with_channels(2);
    let mono = create_test_wav_with_channels(1);

    assert!(
        validate_gapless_source_compatible(
            &stereo.path().to_path_buf().into(),
            2,
            crate::DsdOutputMode::Disabled,
        )
        .is_ok()
    );

    let err = validate_gapless_source_compatible(
        &mono.path().to_path_buf().into(),
        2,
        crate::DsdOutputMode::Disabled,
    )
    .unwrap_err();
    assert!(err.contains("channel"));
    assert!(err.contains("expected 2"));
    assert!(err.contains("got 1"));
}

fn create_minimal_dsf(channels: u32) -> NamedTempFile {
    let block_size = 4096u32;
    let payload = vec![0x69u8; block_size as usize * channels as usize];
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u32.to_le_bytes()); // format version
    fmt.extend_from_slice(&0u32.to_le_bytes()); // format id (DSD raw)
    fmt.extend_from_slice(&(if channels == 1 { 1u32 } else { 2u32 }).to_le_bytes()); // channel type
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&2_822_400u32.to_le_bytes()); // DSD64
    fmt.extend_from_slice(&1u32.to_le_bytes()); // bits per sample (LSB first)
    fmt.extend_from_slice(&64u64.to_le_bytes()); // sample count
    fmt.extend_from_slice(&block_size.to_le_bytes());
    fmt.extend_from_slice(&0u32.to_le_bytes()); // reserved

    let mut fmt_chunk = Vec::new();
    fmt_chunk.extend_from_slice(b"fmt ");
    fmt_chunk.extend_from_slice(&(12u64 + fmt.len() as u64).to_le_bytes());
    fmt_chunk.extend_from_slice(&fmt);

    let mut data_chunk = Vec::new();
    data_chunk.extend_from_slice(b"data");
    data_chunk.extend_from_slice(&(12u64 + payload.len() as u64).to_le_bytes());
    data_chunk.extend_from_slice(&payload);

    let file_size = 28 + fmt_chunk.len() + data_chunk.len();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"DSD ");
    bytes.extend_from_slice(&28u64.to_le_bytes());
    bytes.extend_from_slice(&(file_size as u64).to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&fmt_chunk);
    bytes.extend_from_slice(&data_chunk);

    let temp_file = tempfile::Builder::new().suffix(".dsf").tempfile().unwrap();
    std::fs::write(temp_file.path(), bytes).unwrap();
    temp_file
}

#[test]
fn queue_next_accepts_dsd_source_when_dsd_decoding_enabled() {
    let stereo_dsf = create_minimal_dsf(2);
    let mono_dsf = create_minimal_dsf(1);

    let enabled_engine = crate::engine::AudioEngine::new(crate::EngineConfig {
        sink_type: crate::SinkType::LabNull,
        driver_mode: true,
        input_channels: 2,
        output_channels: 2,
        dsd_output: crate::DsdOutputMode::PcmDecode,
        ..crate::EngineConfig::default()
    })
    .expect("start engine with DSD PCM decode");

    enabled_engine
        .queue_next(stereo_dsf.path().to_path_buf())
        .expect("QueueNext must accept matching-channel DSD source when DSD decoding is enabled");

    let mismatch_err = enabled_engine
        .queue_next(mono_dsf.path().to_path_buf())
        .expect_err("QueueNext must still reject channel-mismatched DSD source");
    assert!(
        mismatch_err.contains("channel mismatch"),
        "expected channel mismatch error, got: {mismatch_err}"
    );
    enabled_engine.shutdown().unwrap();

    let disabled_engine = crate::engine::AudioEngine::new(crate::EngineConfig {
        sink_type: crate::SinkType::LabNull,
        driver_mode: true,
        input_channels: 2,
        output_channels: 2,
        dsd_output: crate::DsdOutputMode::Disabled,
        ..crate::EngineConfig::default()
    })
    .expect("start engine with DSD disabled");

    let disabled_err = disabled_engine
        .queue_next(stereo_dsf.path().to_path_buf())
        .expect_err("QueueNext must reject DSD source when DSD output is disabled");
    assert!(
        disabled_err.contains("DSD output is disabled"),
        "expected DSD disabled error, got: {disabled_err}"
    );
    disabled_engine.shutdown().unwrap();
}

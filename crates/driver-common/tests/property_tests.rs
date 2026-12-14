//! Property-based tests for `driver-common`.

use driver_common::{AudioDriver, ConfigResult, DriverConfig, DriverConfigRequest, NullDriver};
use proptest::prelude::*;

proptest! {
    // INVARIANT: DriverConfig survives JSON serialization round-trip verbatim.
    #[test]
    fn driver_config_serde_roundtrip(
        sample_rate in any::<u32>(),
        buffer_frames in any::<u32>(),
        channel_count in any::<u32>(),
    ) {
        let cfg = DriverConfig::new(sample_rate, buffer_frames, channel_count);
        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: DriverConfig = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(decoded, cfg);

        let sr_only = DriverConfig::with_sample_rate(sample_rate);
        prop_assert_eq!(sr_only.sample_rate, sample_rate);
        prop_assert_eq!(sr_only.buffer_frames, 0);
        prop_assert_eq!(sr_only.channel_count, 0);

        let req = DriverConfigRequest::untracked(cfg);
        prop_assert_eq!(req.request_id, 0);
        prop_assert_eq!(req.config, cfg);
    }

    // INVARIANT: NullDriver never pretends to succeed on initialize/request_config
    // and never writes samples on read_audio.
    #[test]
    fn null_driver_always_reports_unavailable(
        sample_rate in 0u32..=192_000,
        buffer_frames in 0u32..=4096,
        channel_count in 0u32..=32,
        buf_len in 0usize..=128,
    ) {
        let mut driver = NullDriver::new();
        prop_assert!(!driver.status().platform_supported);
        prop_assert!(driver.initialize().is_err());

        let cfg = DriverConfig::new(sample_rate, buffer_frames, channel_count);
        let is_err = matches!(driver.request_config(cfg), ConfigResult::Error(_));
        prop_assert!(is_err);

        let mut buf = vec![0.42f32; buf_len];
        prop_assert_eq!(driver.read_audio(&mut buf), 0);
        prop_assert!(buf.iter().all(|&s| (s - 0.42).abs() < 1e-6));
    }
}

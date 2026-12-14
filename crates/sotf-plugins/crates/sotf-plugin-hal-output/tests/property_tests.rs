// Property-based tests for sotf-plugin-hal-output.
//
// Note: Integration tests intentionally never touch Darwin POSIX `shm_open` or a
// live HAL daemon. Valid channel construction is only exercised when the `hal`
// feature / macOS transport is inactive; parameter validation, bounds rejection,
// serde round-trips, and `PluginParamDef` invariants are exercised unconditionally.

use proptest::prelude::*;
use sotf_host::plugin_params::PluginParamDef;
use sotf_plugin_hal_output::{HalOutputPlugin, HalOutputPluginParams, params::Params};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn rejects_invalid_channel_counts(channels in prop_oneof![Just(0usize), 17usize..=1024usize]) {
        // Channel validation runs before any HAL/shm_open access.
        let res_new = HalOutputPlugin::new(channels);
        prop_assert!(res_new.is_err(), "channel count {channels} must be rejected");

        let res_params = HalOutputPlugin::from_params(HalOutputPluginParams { channels });
        prop_assert!(res_params.is_err(), "from_params with {channels} channels must be rejected");
    }

    #[test]
    fn params_serde_round_trip(channels in 1usize..=16usize) {
        let original = Params { channels };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original, restored);
    }

    #[test]
    fn params_legacy_output_channels_alias_deserializes(channels in 1usize..=16usize) {
        let json = format!(r#"{{"output_channels": {channels}}}"#);
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(restored.channels, channels);
    }

    #[test]
    fn param_def_has_no_adjustable_parameters(
        channels in 1usize..=16usize,
        index in 0usize..=64usize,
        val in -100.0f64..=100.0f64,
    ) {
        let mut params = Params { channels };
        prop_assert_eq!(params.param_value(index), None);
        params.set_param_value(index, val);
        prop_assert_eq!(
            params.channels,
            channels,
            "set_param_value must never mutate construction-only channels"
        );
    }
}

#[cfg(not(all(target_os = "macos", feature = "hal")))]
proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn unavailable_without_hal_feature(channels in 1usize..=16usize) {
        let err = HalOutputPlugin::new(channels).err();
        prop_assert!(
            err.is_some(),
            "without macOS+hal feature, HalOutputPlugin::new({channels}) must fail cleanly"
        );
    }
}

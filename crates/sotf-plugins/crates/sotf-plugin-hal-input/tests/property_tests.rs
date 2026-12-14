// Property-based tests for sotf-plugin-hal-input.
//
// Note: Integration tests intentionally never touch Darwin POSIX `shm_open` or a
// live HAL daemon. Valid channel construction is only exercised when the `hal`
// feature / macOS transport is inactive; parameter validation, bounds rejection,
// serde round-trips, and `PluginParamDef` invariants are exercised unconditionally.

use proptest::prelude::*;
use sotf_host::plugin_params::PluginParamDef;
use sotf_plugin_hal_input::{HalInputPlugin, HalInputPluginParams, params::Params};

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
        let res_new = HalInputPlugin::new(channels);
        prop_assert!(res_new.is_err(), "channel count {channels} must be rejected");

        let res_params = HalInputPlugin::from_params(HalInputPluginParams {
            input_channels: channels,
        });
        prop_assert!(res_params.is_err(), "from_params with {channels} channels must be rejected");
    }

    #[test]
    fn params_serde_round_trip(input_channels in 1usize..=16usize) {
        let original = Params { input_channels };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.input_channels, restored.input_channels);
    }

    #[test]
    fn params_legacy_channels_alias_deserializes(channels in 1usize..=16usize) {
        let json = format!(r#"{{"channels": {channels}}}"#);
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(restored.input_channels, channels);
    }

    #[test]
    fn param_def_valid_integers_round_trip(channels in 1usize..=16usize) {
        let mut params = Params::default();
        params.set_param_value(0, channels as f64);
        prop_assert_eq!(params.input_channels, channels);
        prop_assert_eq!(params.param_value(0), Some(channels as f64));
    }

    #[test]
    fn param_def_rejects_out_of_range_and_fractional(
        initial in 1usize..=16usize,
        bad_val in prop_oneof![
            -100.0f64..=0.99f64,
            16.01f64..=1000.0f64,
            (1u32..=15u32).prop_map(|n| f64::from(n) + 0.5),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ],
    ) {
        let mut params = Params {
            input_channels: initial,
        };
        params.set_param_value(0, bad_val);
        prop_assert_eq!(
            params.input_channels,
            initial,
            "invalid value {} must not mutate input_channels",
            bad_val
        );
    }

    #[test]
    fn param_def_out_of_bounds_index_is_none(
        initial in 1usize..=16usize,
        index in 1usize..=64usize,
    ) {
        let mut params = Params {
            input_channels: initial,
        };
        prop_assert_eq!(params.param_value(index), None);
        params.set_param_value(index, 4.0);
        prop_assert_eq!(params.input_channels, initial);
    }
}

#[cfg(not(all(target_os = "macos", feature = "hal")))]
proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn unavailable_without_hal_feature(channels in 1usize..=16usize) {
        let err = HalInputPlugin::new(channels).err();
        prop_assert!(
            err.is_some(),
            "without macOS+hal feature, HalInputPlugin::new({channels}) must fail cleanly"
        );
    }
}

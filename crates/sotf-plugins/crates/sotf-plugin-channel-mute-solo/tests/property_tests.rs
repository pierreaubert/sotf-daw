// Property-based tests for sotf-plugin-channel-mute-solo.
//
// Invariants exercised:
//   - Finite output for randomized channel counts, states, dim gain, fade time, and inputs.
//   - Disabled (bypass) mode passes signal through unchanged.
//   - Mute exactness: muted channels output zero; unmuted channels pass through unchanged.
//   - Solo precedence: non-soloed channels are silenced when any channel is soloed.
//   - Dim attenuation scales signal by 10^(dim_gain_db / 20).
//   - Silence preservation and reset() determinism.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_channel_mute_solo::{
    ChannelMuteSoloParams, ChannelMuteSoloPlugin, ChannelState, params::Params,
};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn channel_state_strategy() -> impl Strategy<Value = ChannelState> {
    (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(muted, soloed, dimmed)| ChannelState {
        muted,
        soloed,
        dimmed,
    })
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_randomized_states(
        channels in 1usize..=8usize,
        enabled in any::<bool>(),
        dim_gain_db in -60.0f32..=0.0f32,
        fade_ms in 0.0f32..=100.0f32,
        states in prop::collection::vec(channel_state_strategy(), 8),
        sample in -1.0f32..=1.0f32,
    ) {
        let params = ChannelMuteSoloParams {
            enabled,
            channel_states: states[..channels].to_vec(),
            dim_gain_db,
            fade_ms,
        };
        let mut plugin = ChannelMuteSoloPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 64;
        let mut buffer = vec![sample; frames * channels];
        plugin
            .process_in_place(&mut buffer, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buffer.iter().all(|s| s.is_finite()),
            "ChannelMuteSoloPlugin produced non-finite output"
        );
    }

    #[test]
    fn disabled_is_exact_passthrough(
        channels in 1usize..=6usize,
        dim_gain_db in -60.0f32..=0.0f32,
        states in prop::collection::vec(channel_state_strategy(), 6),
        samples in prop::collection::vec(-1.0f32..=1.0f32, 64 * 6),
    ) {
        let params = ChannelMuteSoloParams {
            enabled: false,
            channel_states: states[..channels].to_vec(),
            dim_gain_db,
            fade_ms: 0.0,
        };
        let mut plugin = ChannelMuteSoloPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 64;
        let input = samples[..frames * channels].to_vec();
        let mut buffer = input.clone();
        plugin
            .process_in_place(&mut buffer, &ProcessContext::new(48_000, frames))
            .unwrap();

        for (i, (&inp, &out)) in input.iter().zip(buffer.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() < 1e-6,
                "disabled passthrough mismatch at sample {i}: got {out}, expected {inp}"
            );
        }
    }

    #[test]
    fn mute_solo_dim_exact_gain_rules(
        channels in 2usize..=6usize,
        dim_gain_db in -60.0f32..=0.0f32,
        states in prop::collection::vec(channel_state_strategy(), 6),
        val in -1.0f32..=1.0f32,
    ) {
        let ch_states = states[..channels].to_vec();
        let any_solo = ch_states.iter().any(|s| s.soloed);
        let dim_lin = 10.0f32.powf(dim_gain_db / 20.0);

        let params = ChannelMuteSoloParams {
            enabled: true,
            channel_states: ch_states.clone(),
            dim_gain_db,
            fade_ms: 0.0,
        };
        let mut plugin = ChannelMuteSoloPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 32;
        let mut buffer = vec![val; frames * channels];
        plugin
            .process_in_place(&mut buffer, &ProcessContext::new(48_000, frames))
            .unwrap();

        // Check final frame after instant 0ms fade.
        // Precedence per ChannelMuteSoloPlugin::compute_channel_gain:
        //   solo overrides mute and dim; otherwise mute > dim > unity.
        let last_frame = &buffer[(frames - 1) * channels..];
        for (ch, (&out, st)) in last_frame.iter().zip(ch_states.iter()).enumerate() {
            let expected_gain = if any_solo {
                if st.soloed { 1.0 } else { 0.0 }
            } else if st.muted {
                0.0
            } else if st.dimmed {
                dim_lin
            } else {
                1.0
            };
            let expected = val * expected_gain;
            prop_assert!(
                (out - expected).abs() < 1e-5,
                "ch {ch} (muted={}, solo={}, dim={}, any_solo={}): got {out}, expected {expected}",
                st.muted,
                st.soloed,
                st.dimmed,
                any_solo
            );
        }
    }

    #[test]
    fn silence_preservation(
        channels in 1usize..=6usize,
        dim_gain_db in -60.0f32..=0.0f32,
        fade_ms in 0.0f32..=100.0f32,
        states in prop::collection::vec(channel_state_strategy(), 6),
    ) {
        let params = ChannelMuteSoloParams {
            enabled: true,
            channel_states: states[..channels].to_vec(),
            dim_gain_db,
            fade_ms,
        };
        let mut plugin = ChannelMuteSoloPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 64;
        let mut buffer = vec![0.0f32; frames * channels];
        plugin
            .process_in_place(&mut buffer, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(buffer.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn reset_preserves_settled_routing_determinism(
        dim_gain_db in -60.0f32..=0.0f32,
        fade_ms in 0.0f32..=50.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 128),
    ) {
        let params = ChannelMuteSoloParams {
            enabled: true,
            channel_states: vec![
                ChannelState { muted: false, soloed: false, dimmed: true },
                ChannelState { muted: true, soloed: false, dimmed: false },
            ],
            dim_gain_db,
            fade_ms,
        };
        let mut plugin = ChannelMuteSoloPlugin::try_from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 64);
        let mut buf1 = input.clone();
        plugin.process_in_place(&mut buf1, &ctx).unwrap();

        // Transport reset/seek preserves routing state without altering settled gains.
        plugin.reset();
        let mut buf2 = input;
        plugin.process_in_place(&mut buf2, &ctx).unwrap();

        prop_assert_eq!(buf1, buf2);
    }

    #[test]
    fn parameter_round_trip(
        enabled in any::<bool>(),
        dim_gain_db in -60.0f32..=0.0f32,
        fade_ms in 0.0f32..=100.0f32,
        mute0 in any::<bool>(),
        solo1 in any::<bool>(),
        dim0 in any::<bool>(),
    ) {
        let mut plugin = ChannelMuteSoloPlugin::new(2, true);
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("dim_gain_db"), ParameterValue::Float(dim_gain_db)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("fade_ms"), ParameterValue::Float(fade_ms)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("mute_0"), ParameterValue::Bool(mute0)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("solo_1"), ParameterValue::Bool(solo1)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("dim_0"), ParameterValue::Bool(dim0)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("enabled")), Some(ParameterValue::Bool(enabled)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("dim_gain_db")), Some(ParameterValue::Float(dim_gain_db)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("fade_ms")), Some(ParameterValue::Float(fade_ms)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("mute_0")), Some(ParameterValue::Bool(mute0)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("solo_1")), Some(ParameterValue::Bool(solo1)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("dim_0")), Some(ParameterValue::Bool(dim0)));
    }

    #[test]
    fn params_serde_round_trip(
        enabled in any::<bool>(),
        dim_gain_db in -60.0f32..=0.0f32,
        fade_ms in 0.0f32..=100.0f32,
    ) {
        let original = Params {
            enabled,
            dim_gain_db,
            fade_ms,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.enabled, restored.enabled);
        prop_assert!((original.dim_gain_db - restored.dim_gain_db).abs() < 1e-6);
        prop_assert!((original.fade_ms - restored.fade_ms).abs() < 1e-6);
    }
}

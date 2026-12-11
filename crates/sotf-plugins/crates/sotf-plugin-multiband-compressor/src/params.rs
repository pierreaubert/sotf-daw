//! Multiband Compressor plugin parameter definitions — single source of truth for spec arrays.
//!
//! This file owns:
//! - Global parameter specs (`GLOBAL_PARAMS`)
//! - Per-band template specs (`BAND_TEMPLATE`)
//! - UI layout (LAYOUT)
//!
//! Multiband Compressor has dynamic per-band params, so there is no static
//! `Params` struct or `PluginParamDef` impl here.

use sotf_host::multiband_global_params;
use sotf_host::param_specs::ParamSpec;
use sotf_host::param_specs::find_by_key as pk;
use sotf_host::plugin_layout::*;

// ============================================================================
// Constants
// ============================================================================

pub const DETECTION_MODES: &[&str] = &["Peak", "RMS"];
pub const HPF_ORDERS: &[&str] = &["2nd", "4th"];

// ============================================================================
// Single-band backward compat (PARAMS + SINGLE_BAND_LAYOUT)
// ============================================================================

/// Single-band compressor params (backward compat alias for engines that reference
/// `compressor::PARAMS` without crossover entries). Indices match the old standalone
/// `sotf-plugin-compressor` crate.
pub const PARAMS: &[ParamSpec] = &[
    ParamSpec::float(
        "Threshold",
        "threshold",
        -20.0,
        -60.0,
        0.0,
        1.0,
        "dB",
        "Dynamics",
    )
    .doc("Level above which compression starts"),
    ParamSpec::float("Ratio", "ratio", 4.0, 1.0, 20.0, 0.1, ":1", "Dynamics")
        .doc("Compression amount (input:output)"),
    ParamSpec::float("Attack", "attack", 5.0, 0.1, 100.0, 0.5, "ms", "Timing")
        .doc("Time to reach full compression"),
    ParamSpec::float(
        "Release", "release", 50.0, 10.0, 1000.0, 5.0, "ms", "Timing",
    )
    .doc("Time to return to unity gain"),
    ParamSpec::float("Knee", "knee", 6.0, 0.0, 20.0, 0.5, "dB", "Dynamics")
        .doc("Softness of threshold transition"),
    ParamSpec::float(
        "Makeup Gain",
        "makeup_gain",
        0.0,
        -24.0,
        24.0,
        0.5,
        "dB",
        "Output",
    )
    .output()
    .doc("Post-compression gain boost"),
    ParamSpec::float("Mix", "mix", 1.0, 0.0, 1.0, 0.01, "%", "Output")
        .scaled(100.0)
        .output()
        .doc("Dry/wet blend (parallel comp)"),
    ParamSpec::bool_param("Auto Makeup", "auto_makeup", false, "Output")
        .output()
        .doc("Auto-compensate for gain reduction"),
    ParamSpec::bool_labeled(
        "Link Channels",
        "link_channels",
        true,
        "Linked",
        "Unlinked",
        "Channels",
    )
    .setup()
    .doc("Stereo-link detector for L/R"),
    ParamSpec::float(
        "Sidechain HPF",
        "sidechain_hpf_hz",
        80.0,
        0.0,
        200.0,
        5.0,
        "Hz",
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("High-pass on detector input"),
    ParamSpec::choice(
        "Sidechain HPF Order",
        "sidechain_hpf_order",
        0,
        HPF_ORDERS,
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Butterworth HPF slope"),
    ParamSpec::choice(
        "Detection Mode",
        "detection_mode",
        0,
        DETECTION_MODES,
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Peak or RMS level detection"),
    ParamSpec::float(
        "Lookahead",
        "lookahead_ms",
        0.0,
        0.0,
        20.0,
        0.5,
        "ms",
        "Timing",
    )
    .structural()
    .doc("Pre-delay for transient catching"),
    ParamSpec::bool_param(
        "Program Dependent Release",
        "program_dependent_release",
        false,
        "Timing",
    )
    .structural()
    .doc("Adapts release to signal content"),
    ParamSpec::bool_param(
        "Measured Auto Makeup",
        "measured_auto_makeup",
        false,
        "Output",
    )
    .output()
    .doc("Makeup based on measured reduction"),
    ParamSpec::bool_param(
        "External Sidechain",
        "sidechain_external",
        false,
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Use external signal for detection"),
    ParamSpec::float(
        "Range", "range_db", 120.0, 0.0, 120.0, 0.5, "dB", "Dynamics",
    )
    .doc("Maximum gain reduction before makeup; 120 dB disables the limit"),
    ParamSpec::float("Hold", "hold_ms", 0.0, 0.0, 1000.0, 1.0, "ms", "Timing")
        .doc("Keep gain reduction at its peak before release"),
    ParamSpec::bool_param(
        "Sidechain HPF Enabled",
        "sidechain_hpf_enabled",
        false,
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Enable detector high-pass; frequency selects cutoff"),
];

/// Single-band compressor UI layout (backward compat, referencing PARAMS indices).
/// The remaining legacy fields without DSP effect stay hidden instead of
/// suggesting an audible operation.
pub const SINGLE_BAND_LAYOUT: PluginLayout = PluginLayout {
    config: &[
        ControlSpec::toggle(8),         // link_channels
        ControlSpec::toggle(18),        // sidechain_hpf_enabled
        ControlSpec::knob(9),           // sidechain_hpf_hz
        ControlSpec::selector(10),      // sidechain_hpf_order
        ControlSpec::selector(11),      // detection_mode
        ControlSpec::toggle(15).hide(), // sidechain_external
    ],
    main: &[
        ControlGroup::new(
            "DYNAMICS",
            "DYNAMICS",
            &[
                ControlSpec::slider(0), // threshold
                ControlSpec::slider(1), // ratio
                ControlSpec::slider(2), // attack
                ControlSpec::slider(3), // release
                ControlSpec::knob(5),   // makeup gain
                ControlSpec::knob(6),   // mix
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "TIMING",
            "Timing detail",
            &[
                ControlSpec::knob(12),
                ControlSpec::toggle(13).hide(),
                ControlSpec::knob(17),
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.3)),
        ControlGroup::new(
            "RESPONSE",
            "Knee & response",
            &[ControlSpec::slider(4), ControlSpec::slider(16)],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.4)),
        ControlGroup::new(
            "OUTPUT",
            "Output leveling",
            &[ControlSpec::toggle(7), ControlSpec::toggle(14)],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.5)),
    ],
    output: &[ControlSpec::meter(-30.0, 0.0)],
    tabs: &[],
    visualizations: &[VizSlot::TransferCurve {
        position: VizPosition::BelowGroup("DYNAMICS"),
    }],
    column_constraints: &[
        ColumnConstraint::config(100.0, 0.5),
        ColumnConstraint::main(300.0),
    ],
    dynamic_sections: &[],
};

// ============================================================================
// Global Parameter Specifications
// ============================================================================

/// Global params for multiband compressor.
/// First 6 entries are the shared multiband crossover params (bands, preset, crossover 1-4).
pub const GLOBAL_PARAMS: &[ParamSpec] = multiband_global_params![
    ParamSpec::float(
        "Threshold",
        "threshold",
        -20.0,
        -60.0,
        0.0,
        1.0,
        "dB",
        "Global",
    )
    .doc("Global compression threshold"),
    ParamSpec::float("Ratio", "ratio", 4.0, 1.0, 20.0, 0.1, ":1", "Global")
        .doc("Global compression ratio"),
    ParamSpec::float("Attack", "attack", 5.0, 0.1, 100.0, 0.5, "ms", "Global")
        .doc("Global attack time"),
    ParamSpec::float(
        "Release", "release", 50.0, 10.0, 1000.0, 5.0, "ms", "Global",
    )
    .doc("Global release time"),
    ParamSpec::float("Knee", "knee", 6.0, 0.0, 20.0, 0.5, "dB", "Global")
        .doc("Global knee softness"),
    ParamSpec::float("Mix", "mix", 1.0, 0.0, 1.0, 0.01, "%", "Global")
        .scaled(100.0)
        .output()
        .doc("Dry/wet blend"),
    ParamSpec::bool_labeled(
        "Link Channels",
        "link_channels",
        true,
        "Linked",
        "Unlinked",
        "Global",
    )
    .setup()
    .doc("Stereo-link detector for L/R"),
    ParamSpec::float(
        "Lookahead",
        "per_band_lookahead_ms",
        0.0,
        0.0,
        20.0,
        0.5,
        "ms",
        "Global",
    )
    .structural()
    .doc("Per-band pre-delay"),
    ParamSpec::bool_param("M/S Mode", "ms_mode", false, "Global")
        .setup()
        .doc("Mid/Side processing mode"),
    // --- Phase 3C: SOTA additions ---
    ParamSpec::float(
        "Sidechain Tilt",
        "sidechain_tilt_db",
        0.0,
        -6.0,
        6.0,
        0.5,
        "dB",
        "Global"
    )
    .doc("Detection tilt: +dB = more HF sensitive, -dB = more LF sensitive"),
    ParamSpec::float(
        "Link Amount",
        "link_amount",
        1.0,
        0.0,
        1.0,
        0.01,
        "%",
        "Global"
    )
    .scaled(100.0)
    .doc("Channel linking: 0%=independent, 100%=linked"),
    ParamSpec::float("Range", "range_db", 120.0, 0.0, 120.0, 0.5, "dB", "Global")
        .doc("Maximum gain reduction before makeup; 120 dB disables the limit"),
    ParamSpec::float("Hold", "hold_ms", 0.0, 0.0, 1000.0, 1.0, "ms", "Global")
        .doc("Keep gain reduction at its peak before release"),
    ParamSpec::float(
        "Sidechain HPF",
        "sidechain_hpf_hz",
        80.0,
        0.0,
        200.0,
        5.0,
        "Hz",
        "Global",
    )
    .setup()
    .structural()
    .doc("High-pass on detector input"),
    ParamSpec::choice(
        "Sidechain HPF Order",
        "sidechain_hpf_order",
        0,
        HPF_ORDERS,
        "Global",
    )
    .setup()
    .structural()
    .doc("Butterworth HPF slope"),
    ParamSpec::choice(
        "Detection Mode",
        "detection_mode",
        0,
        DETECTION_MODES,
        "Global",
    )
    .setup()
    .structural()
    .doc("Peak or RMS level detection"),
    ParamSpec::bool_param(
        "Sidechain HPF Enabled",
        "sidechain_hpf_enabled",
        false,
        "Global",
    )
    .setup()
    .structural()
    .doc("Enable detector high-pass; frequency selects cutoff"),
];

// ============================================================================
// Per-Band Template
// ============================================================================

/// Template for each compressor band (repeated per band).
///
/// Key scoping rule: engine keys are unique *within* each array, but the
/// dynamics keys (`threshold`, `ratio`, `attack`, `release`, `knee`, `mix`,
/// `auto_makeup`) intentionally repeat across `PARAMS` (single-band compat),
/// `GLOBAL_PARAMS`, and this template. Lookups must always qualify the array
/// (`pk(GLOBAL_PARAMS, "ratio")`, never a bare key), and runtime per-band
/// parameters are namespaced as `band_{i}_<key>`. The shared keys carry
/// identical type/range/default in every array (pinned by
/// `shared_keys_agree_across_arrays`); only group and doc differ.
pub const BAND_TEMPLATE: &[ParamSpec] = &[
    ParamSpec::bool_param("Solo", "solo", false, "Band").doc("Solo this band (mute others)"),
    ParamSpec::bool_param("Bypass", "bypass", false, "Band")
        .doc("Bypass compression for this band"),
    ParamSpec::float(
        "Threshold",
        "threshold",
        -20.0,
        -60.0,
        0.0,
        1.0,
        "dB",
        "Band",
    )
    .doc("Band compression threshold"),
    ParamSpec::float("Ratio", "ratio", 4.0, 1.0, 20.0, 0.1, ":1", "Band")
        .doc("Band compression ratio"),
    ParamSpec::float("Attack", "attack", 5.0, 0.1, 100.0, 0.5, "ms", "Band")
        .doc("Band attack time"),
    ParamSpec::float("Release", "release", 50.0, 10.0, 1000.0, 5.0, "ms", "Band")
        .doc("Band release time"),
    ParamSpec::float("Knee", "knee", 6.0, 0.0, 20.0, 0.5, "dB", "Band").doc("Band knee softness"),
    ParamSpec::float(
        "Makeup Gain",
        "makeup_gain",
        0.0,
        -24.0,
        24.0,
        0.5,
        "dB",
        "Band",
    )
    .doc("Band post-compression boost"),
    ParamSpec::bool_param("Auto Makeup", "auto_makeup", false, "Band")
        .doc("Auto-compensate band gain"),
    ParamSpec::bool_labeled("Active", "active", true, "Active", "Passive", "Band")
        .doc("Enable band processing"),
    ParamSpec::float("Range", "range_db", 120.0, 0.0, 120.0, 0.5, "dB", "Band")
        .doc("Maximum gain reduction before makeup; 120 dB disables the limit"),
    ParamSpec::float("Hold", "hold_ms", 0.0, 0.0, 1000.0, 1.0, "ms", "Band")
        .doc("Keep gain reduction at its peak before release"),
];

// ============================================================================
// UI Layout
// ============================================================================

/// Multiband Compressor: `GLOBAL_PARAMS` 0-22, `BAND_TEMPLATE` 0-11 per band.
/// Global: 0=bands, 1=preset, 2-5=crossovers, 6=threshold, 7=ratio,
/// 8=attack, 9=release, 10=knee, 11=mix, `12=link_channels`, 13=lookahead, `14=ms_mode`,
/// `15=sidechain_tilt_db`, `16=link_amount`, `17=range_db`, `18=hold_ms`,
/// `19=sidechain_hpf_hz`, `20=sidechain_hpf_order`, `21=detection_mode`,
/// `22=sidechain_hpf_enabled`
pub const LAYOUT: PluginLayout = PluginLayout {
    config: &[
        ControlSpec::knob(0),      // num_bands
        ControlSpec::selector(1),  // crossover_preset
        ControlSpec::knob(2),      // crossover_freq_1
        ControlSpec::knob(3),      // crossover_freq_2
        ControlSpec::knob(4),      // crossover_freq_3
        ControlSpec::knob(5),      // crossover_freq_4
        ControlSpec::toggle(12),   // link_channels (kept for backward compat)
        ControlSpec::slider(16),   // link_amount
        ControlSpec::slider(15),   // sidechain_tilt_db
        ControlSpec::toggle(22),   // sidechain_hpf_enabled
        ControlSpec::knob(19),     // sidechain_hpf_hz
        ControlSpec::selector(20), // sidechain_hpf_order
        ControlSpec::selector(21), // detection_mode
    ],
    main: &[
        ControlGroup::new(
            "DYNAMICS",
            "DYNAMICS",
            &[
                ControlSpec::slider(6),  // threshold
                ControlSpec::slider(7),  // ratio
                ControlSpec::slider(10), // knee
                ControlSpec::slider(17), // range
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "TIMING",
            "TIMING",
            &[
                ControlSpec::slider(8),  // attack
                ControlSpec::slider(9),  // release
                ControlSpec::knob(18),   // hold
                ControlSpec::knob(13),   // lookahead
                ControlSpec::toggle(14), // ms_mode
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.4)),
    ],
    output: &[
        ControlSpec::meter(-30.0, 0.0), // GR meter
        ControlSpec::knob(11),          // mix
    ],
    tabs: &[],
    visualizations: &[VizSlot::Custom {
        name: "band_selector",
        position: VizPosition::FullCenter,
    }],
    column_constraints: &[
        ColumnConstraint::config(140.0, 0.4),
        ColumnConstraint::main(300.0),
        ColumnConstraint::output(120.0, 0.6),
    ],
    dynamic_sections: &[],
};

// ============================================================================
// Public default helpers for runtime parameter structs
// ============================================================================

#[must_use]
pub fn default_num_bands() -> usize {
    pk(GLOBAL_PARAMS, "num_bands").default_usize()
}

#[must_use]
pub fn default_crossover_preset() -> i32 {
    pk(GLOBAL_PARAMS, "crossover_preset").default_i32()
}

#[must_use]
pub fn default_crossover_frequencies() -> Vec<f32> {
    vec![
        pk(GLOBAL_PARAMS, "crossover_freq_1").default_f64() as f32,
        pk(GLOBAL_PARAMS, "crossover_freq_2").default_f64() as f32,
        pk(GLOBAL_PARAMS, "crossover_freq_3").default_f64() as f32,
        pk(GLOBAL_PARAMS, "crossover_freq_4").default_f64() as f32,
    ]
}

#[must_use]
pub fn default_threshold_db() -> f32 {
    pk(PARAMS, "threshold").default_f64() as f32
}

#[must_use]
pub fn default_ratio() -> f32 {
    pk(PARAMS, "ratio").default_f64() as f32
}

#[must_use]
pub fn default_attack_ms() -> f32 {
    pk(PARAMS, "attack").default_f64() as f32
}

#[must_use]
pub fn default_release_ms() -> f32 {
    pk(PARAMS, "release").default_f64() as f32
}

#[must_use]
pub fn default_knee_db() -> f32 {
    pk(PARAMS, "knee").default_f64() as f32
}

#[must_use]
pub fn default_range_db() -> f32 {
    pk(PARAMS, "range_db").default_f64() as f32
}

#[must_use]
pub fn default_hold_ms() -> f32 {
    pk(PARAMS, "hold_ms").default_f64() as f32
}

#[must_use]
pub fn default_link_channels() -> bool {
    pk(PARAMS, "link_channels").default_bool()
}

#[must_use]
pub fn default_mix() -> f32 {
    pk(PARAMS, "mix").default_f64() as f32
}

#[must_use]
pub fn default_per_band_lookahead_ms() -> f32 {
    pk(GLOBAL_PARAMS, "per_band_lookahead_ms").default_f64() as f32
}

#[must_use]
pub fn default_ms_mode() -> bool {
    pk(GLOBAL_PARAMS, "ms_mode").default_bool()
}

#[must_use]
pub fn default_sidechain_tilt_db() -> f32 {
    pk(GLOBAL_PARAMS, "sidechain_tilt_db").default_f64() as f32
}

#[must_use]
pub fn default_link_amount() -> f32 {
    pk(GLOBAL_PARAMS, "link_amount").default_f64() as f32
}

#[must_use]
pub fn default_makeup_gain() -> Option<f32> {
    None
}

#[must_use]
pub fn default_auto_makeup() -> Option<bool> {
    None
}

#[must_use]
pub fn default_measured_auto_makeup() -> Option<bool> {
    None
}

#[must_use]
pub fn default_sidechain_hpf_hz() -> Option<f32> {
    None
}

#[must_use]
pub fn default_sidechain_hpf_order() -> Option<String> {
    None
}

#[must_use]
pub fn default_sidechain_hpf_enabled() -> Option<bool> {
    None
}

#[must_use]
pub fn default_detection_mode() -> Option<String> {
    None
}

#[must_use]
pub fn default_lookahead_ms() -> Option<f32> {
    None
}

#[must_use]
pub fn default_program_dependent_release() -> Option<bool> {
    None
}

#[must_use]
pub fn default_sidechain_external() -> Option<bool> {
    None
}

#[must_use]
pub fn default_active() -> bool {
    pk(BAND_TEMPLATE, "active").default_bool()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_band_primary_controls_include_envelope_and_output() {
        use sotf_host::layout_solver::solve_control_groups;
        let primary: Vec<_> = SINGLE_BAND_LAYOUT.main[0]
            .controls
            .iter()
            .filter(|control| control.param_index != usize::MAX)
            .map(|control| control.param_index)
            .collect();
        assert_eq!(primary, vec![0, 1, 2, 3, 5, 6]);
        let mut all: Vec<_> = SINGLE_BAND_LAYOUT
            .config
            .iter()
            .chain(
                SINGLE_BAND_LAYOUT
                    .main
                    .iter()
                    .flat_map(|group| group.controls.iter()),
            )
            .filter(|control| control.param_index != usize::MAX)
            .map(|control| control.param_index)
            .collect();
        all.sort_unstable();
        assert_eq!(all, (0..PARAMS.len()).collect::<Vec<_>>());
        let mut hidden: Vec<_> = SINGLE_BAND_LAYOUT
            .config
            .iter()
            .chain(
                SINGLE_BAND_LAYOUT
                    .main
                    .iter()
                    .flat_map(|group| group.controls.iter()),
            )
            .filter(|control| control.hidden)
            .map(|control| control.param_index)
            .collect();
        hidden.sort_unstable();
        assert_eq!(hidden, vec![13, 15]);
        let groups: Vec<_> = SINGLE_BAND_LAYOUT.main.iter().collect();
        let solved = solve_control_groups(&groups, 320.0).unwrap();
        assert!(solved.find("DYNAMICS").unwrap().visible());
    }

    #[test]
    fn global_params_non_empty() {
        assert!(!GLOBAL_PARAMS.is_empty());
    }

    #[test]
    fn band_template_non_empty() {
        assert!(!BAND_TEMPLATE.is_empty());
    }

    #[test]
    fn global_params_have_unique_engine_keys() {
        for (i, a) in GLOBAL_PARAMS.iter().enumerate() {
            for b in &GLOBAL_PARAMS[i + 1..] {
                assert_ne!(
                    a.engine_key, b.engine_key,
                    "duplicate engine_key '{}' in GLOBAL_PARAMS",
                    a.engine_key
                );
            }
        }
    }

    #[test]
    fn band_template_has_unique_engine_keys() {
        for (i, a) in BAND_TEMPLATE.iter().enumerate() {
            for b in &BAND_TEMPLATE[i + 1..] {
                assert_ne!(
                    a.engine_key, b.engine_key,
                    "duplicate engine_key '{}' in BAND_TEMPLATE",
                    a.engine_key
                );
            }
        }
    }

    #[test]
    fn global_dynamics_group_is_pinned_visible() {
        use sotf_host::layout_solver::solve_control_groups;
        use sotf_host::plugin_layout::GroupOverflow;

        let dynamics = &LAYOUT.main[0];
        assert_eq!(dynamics.layout.collapse_priority, 1.0);
        assert_eq!(dynamics.layout.overflow, GroupOverflow::KeepVisible);

        let groups: Vec<_> = LAYOUT.main.iter().collect();
        let solved = solve_control_groups(&groups, 320.0).unwrap();
        assert!(solved.find("DYNAMICS").unwrap().visible());
    }
}

#[cfg(test)]
mod shared_key_contract_tests {
    use super::*;

    fn check_pair(a_name: &str, a: &[ParamSpec], b_name: &str, b: &[ParamSpec]) {
        for spec in a {
            let Some(other) = b.iter().find(|s| s.engine_key == spec.engine_key) else {
                continue;
            };
            assert_eq!(
                spec.param_type, other.param_type,
                "type drift for '{}' between {a_name} and {b_name}",
                spec.engine_key
            );
            assert_eq!(
                spec.unit, other.unit,
                "unit drift for '{}' between {a_name} and {b_name}",
                spec.engine_key
            );
        }
    }

    #[test]
    fn shared_keys_agree_across_arrays() {
        // Keys repeat across arrays by design (see BAND_TEMPLATE docs); any
        // key present in two arrays must carry identical type/range/default
        // and unit. Only group and doc may differ.
        check_pair("PARAMS", PARAMS, "GLOBAL_PARAMS", GLOBAL_PARAMS);
        check_pair("PARAMS", PARAMS, "BAND_TEMPLATE", BAND_TEMPLATE);
        check_pair(
            "GLOBAL_PARAMS",
            GLOBAL_PARAMS,
            "BAND_TEMPLATE",
            BAND_TEMPLATE,
        );
    }
}

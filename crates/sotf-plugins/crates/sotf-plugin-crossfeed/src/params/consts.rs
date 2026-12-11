use sotf_host::param_specs::ParamSpec;
use sotf_host::plugin_layout::*;

pub const MODE_LABELS: &[&str] = &["Disable", "Bauer", "Meier", "Multiband", "HRTF"];

pub const PRESET_LABELS: &[&str] = &["Default", "Cmoy", "Meier", "Mb", "Off", "HRTF"];

pub const PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("Mode", "mode", 3, MODE_LABELS, "General")
        .structural()
        .setup()
        .doc("Crossfeed algorithm selection"),
    ParamSpec::choice("Preset", "preset", 0, PRESET_LABELS, "General")
        .structural()
        .setup()
        .doc("Load preset parameter values"),
    ParamSpec::bool_param("Enabled", "enabled", true, "General")
        .setup()
        .doc("Enable crossfeed processing"),
    ParamSpec::float("Mix", "mix", 1.0, 0.0, 1.0, 0.05, "%", "General")
        .scaled(100.0)
        .output()
        .doc("Dry/wet blend"),
    // Bauer
    ParamSpec::float(
        "Bauer Cutoff",
        "bauer_fcut_hz",
        700.0,
        400.0,
        1000.0,
        10.0,
        "Hz",
        "Bauer",
    )
    .doc("Bauer shelving filter frequency"),
    ParamSpec::float(
        "Bauer Feed",
        "bauer_feed_db",
        4.5,
        0.0,
        15.0,
        0.5,
        "dB",
        "Bauer",
    )
    .doc("Bauer cross-feed level"),
    // Meier
    ParamSpec::float(
        "Meier Level",
        "meier_level",
        30.0,
        0.0,
        100.0,
        1.0,
        "%",
        "Meier",
    )
    .doc("Meier crossfeed strength"),
    // Multiband
    ParamSpec::float(
        "MB Low Freq",
        "mb_low_freq_hz",
        150.0,
        50.0,
        500.0,
        5.0,
        "Hz",
        "Multiband",
    )
    .doc("Low/mid band split frequency"),
    ParamSpec::float(
        "MB Mid/High Freq",
        "mb_mid_high_freq_hz",
        5700.0,
        2000.0,
        15000.0,
        50.0,
        "Hz",
        "Multiband",
    )
    .doc("Mid/high band split frequency"),
    ParamSpec::float(
        "MB Low Feed",
        "mb_low_feed_db",
        -3.0,
        -60.0,
        0.0,
        0.5,
        "dB",
        "Multiband",
    )
    .doc("Low band cross-feed level"),
    ParamSpec::float(
        "MB Mid Feed",
        "mb_mid_feed_db",
        -6.0,
        -60.0,
        0.0,
        0.5,
        "dB",
        "Multiband",
    )
    .doc("Mid band cross-feed level"),
    ParamSpec::float(
        "MB High Feed",
        "mb_high_feed_db",
        -12.0,
        -60.0,
        0.0,
        0.5,
        "dB",
        "Multiband",
    )
    .doc("High band cross-feed level"),
    // ITD (Interaural Time Difference)
    ParamSpec::float(
        "ITD Delay",
        "itd_delay_ms",
        0.0,
        0.0,
        1.0,
        0.01,
        "ms",
        "General",
    )
    .doc("Interaural time difference"),
    // Auto Gain
    ParamSpec::bool_param("Auto Gain", "autogain_enabled", false, "Auto Gain")
        .output()
        .doc("Auto-normalize output level"),
    ParamSpec::float(
        "Target LUFS",
        "autogain_target_lufs",
        -18.0,
        -40.0,
        -12.0,
        0.5,
        "LUFS",
        "Auto Gain",
    )
    .output()
    .doc("Target loudness level"),
    ParamSpec::float(
        "Max Gain",
        "autogain_max_gain_db",
        12.0,
        0.0,
        24.0,
        1.0,
        "dB",
        "Auto Gain",
    )
    .output()
    .doc("Maximum auto gain correction"),
    ParamSpec::float(
        "Smoothing",
        "autogain_smoothing_ms",
        100.0,
        10.0,
        5000.0,
        10.0,
        "ms",
        "Auto Gain",
    )
    .output()
    .doc("Auto gain transition time"),
    // Head tracking (appended at index 17; indices 0..=16 are frozen for
    // saved-state, native, and FFI address compatibility).
    ParamSpec::float(
        "Head Yaw",
        "head_yaw_deg",
        0.0,
        -90.0,
        90.0,
        1.0,
        "deg",
        "Head Tracking",
    )
    .doc("Head yaw angle for differential ITD"),
];

/// Crossfeed: idx 0=mode, 1=preset, 2=enabled, 3=mix,
/// `4=bauer_fcut`, `5=bauer_feed`, `6=meier_level`,
/// `7=mb_low_freq`, `8=mb_mid_high_freq`, `9=mb_low_feed`, `10=mb_mid_feed`, `11=mb_high_feed`,
/// `12=itd_delay_ms`,
/// `13=autogain_enabled`, `14=target_lufs`, `15=max_gain`, 16=smoothing,
/// `17=head_yaw_deg` (appended; earlier indices are frozen)
pub const LAYOUT: PluginLayout = PluginLayout {
    config: &[
        ControlSpec::selector(1), // crossfeed_preset
    ],
    main: &[
        ControlGroup::new(
            "DISABLED",
            "MODE",
            &[
                ControlSpec::button_set(0, MODE_LABELS),
                ControlSpec::knob(3),
            ],
        )
        .visible_when(ParamCondition::choice(0, 0))
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "BAUER",
            "BAUER",
            &[
                ControlSpec::button_set(0, MODE_LABELS), // mode
                ControlSpec::knob(3),                    // mix
                ControlSpec::knob(4),                    // bauer_fcut_hz
                ControlSpec::knob(5),                    // bauer_feed_db
            ],
        )
        .visible_when(ParamCondition::choice(0, 1))
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "meier",
            "MEIER",
            &[
                ControlSpec::button_set(0, MODE_LABELS),
                ControlSpec::knob(3), // mix
                ControlSpec::knob(6), // meier_level
            ],
        )
        .visible_when(ParamCondition::choice(0, 2))
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "MULTIBAND",
            "MULTIBAND",
            &[
                ControlSpec::button_set(0, MODE_LABELS), // mode
                ControlSpec::knob(3),                    // mix
                ControlSpec::knob(7),                    // mb_low_freq_hz
                ControlSpec::knob(9),                    // mb_low_feed_db
            ],
        )
        .visible_when(ParamCondition::choice(0, 3))
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "MULTIBAND DETAIL",
            "MULTIBAND DETAIL",
            &[
                ControlSpec::knob(8),  // mb_mid_high_freq_hz
                ControlSpec::knob(10), // mb_mid_feed_db
                ControlSpec::knob(11), // mb_high_feed_db
            ],
        )
        .visible_when(ParamCondition::choice(0, 3))
        .with_layout(GroupLayoutHints::inferred().priority(0.5)),
        ControlGroup::new(
            "HRTF",
            "HRTF",
            &[
                ControlSpec::button_set(0, MODE_LABELS),
                ControlSpec::knob(3),
            ],
        )
        .visible_when(ParamCondition::choice(0, 4))
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "OPTIONS",
            "OPTIONS",
            &[ControlSpec::toggle(2), ControlSpec::knob(12)],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.4)),
        // Head yaw steers the differential ITD in every active mode, so it
        // stays visible regardless of the selected mode.
        ControlGroup::new(
            "head-tracking",
            "HEAD TRACKING",
            &[ControlSpec::knob(17)], // head_yaw_deg
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.4)),
    ],
    output: &[
        ControlSpec::knob(14).enabled_when(ParamCondition::bool(13, true)), // target_lufs
        ControlSpec::toggle(13),                                            // autogain_enabled
        ControlSpec::knob(15).enabled_when(ParamCondition::bool(13, true)), // max_gain
        ControlSpec::knob(16).enabled_when(ParamCondition::bool(13, true)), // smoothing
    ],
    tabs: &[],
    visualizations: &[],
    column_constraints: &[
        ColumnConstraint::main(300.0),
        ColumnConstraint::output(120.0, 0.6),
    ],
    dynamic_sections: &[],
};

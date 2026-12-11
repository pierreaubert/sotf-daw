//! Resampler plugin parameter definitions.
//!
//! Static `ParamSpec` metadata for documentation generation and UI descriptors.
//! Runtime parameter construction in `resampler_plugin.rs` is the source of
//! truth for the audio thread; this module mirrors the user-visible surface.

use sotf_host::param_specs::ParamSpec;

pub const PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "Quality",
        "quality",
        1,
        &["Fast", "Medium", "High"],
        "Quality",
    )
    .structural()
    .setup()
    .doc("Resampling quality: fast (64-tap), medium (128-tap), high (256-tap) sinc filter"),
    ParamSpec::bool_param("Dynamic Ratio", "dynamic_ratio", false, "Ratio")
        .setup()
        .doc("Enable ratio updates. Equal-rate mode changes require a fresh or reset stream; the runtime descriptor is structural for equal-rate instances and realtime otherwise."),
    ParamSpec::float("Ratio", "ratio", 1.0, 0.25, 4.0, 0.01, "", "Ratio")
        .doc("Current resampling ratio (only adjustable when Dynamic Ratio is enabled)"),
    ParamSpec::bool_param("Cutoff Smoothing", "cutoff_smoothing", false, "Ratio")
        .setup()
        .doc("Smooth upward cutoff-table widening at most one prepared table per selection call (control call plus once per backend chunk); downward narrowing stays immediate for alias safety. Default off preserves legacy audio."),
];

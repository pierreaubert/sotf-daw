use sotf_plugins::{CrossfeedMode, CrossfeedPreset};

#[expect(clippy::trivially_copy_pass_by_ref, reason = "invoked through the impl_param_accessors macro, which passes field references for every field type; the reference keeps one shared macro arm for all accessor types")]
pub(super) fn crossfeed_mode_to_index(mode: &CrossfeedMode) -> f64 {
    match mode {
        CrossfeedMode::Off => 0.0,
        CrossfeedMode::Bauer => 1.0,
        CrossfeedMode::Meier => 2.0,
        CrossfeedMode::Mb => 3.0,
        CrossfeedMode::Hrtf => 4.0,
    }
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "invoked through the impl_param_accessors macro, which passes field references for every field type; the reference keeps one shared macro arm for all accessor types")]
pub(super) fn crossfeed_preset_to_index(preset: &CrossfeedPreset) -> f64 {
    match preset {
        CrossfeedPreset::Default => 0.0,
        CrossfeedPreset::Cmoy => 1.0,
        CrossfeedPreset::Meier => 2.0,
        CrossfeedPreset::Mb => 3.0,
        CrossfeedPreset::Off => 4.0,
        CrossfeedPreset::Hrtf => 5.0,
    }
}

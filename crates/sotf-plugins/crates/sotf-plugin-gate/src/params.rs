//! Gate plugin parameter definitions — single source of truth.
//!
//! This file owns:
//! - Parameter specs (PARAMS array)
//! - UI layout (LAYOUT)
//! - Serializable state (Params struct with serde defaults)
//! - Index↔field mapping (`PluginParamDef` impl)
//!
//! Adding a parameter: add to PARAMS, add field to Params, add match arms.
//! Nothing else needs to change.

use crate::{GateMode, MODES};
use serde::{Deserialize, Serialize};
use sotf_host::param_specs::{ParamSpec, find_by_key as pk};
use sotf_host::plugin_layout::*;
use sotf_host::plugin_params::PluginParamDef;

// ============================================================================
// Detection Mode / HPF Order Constants
// ============================================================================

pub const DETECTION_MODES: &[&str] = &["Peak", "RMS"];
pub const HPF_ORDERS: &[&str] = &["2nd", "4th"];

// ============================================================================
// Parameter Specifications
// ============================================================================

pub const PARAMS: &[ParamSpec] = &[
    ParamSpec::float(
        "Threshold",
        "threshold",
        -40.0,
        -80.0,
        0.0,
        1.0,
        "dB",
        "Dynamics",
    )
    .doc("Center of the gate's attenuation knee"),
    ParamSpec::float("Ratio", "ratio", 10.0, 1.0, 100.0, 0.1, ":1", "Dynamics")
        .doc("Effect slope R-1 per detector dB outside the knee; expansion output ratio R:1"),
    ParamSpec::float("Attack", "attack", 1.0, 0.1, 50.0, 0.1, "ms", "Timing")
        .doc("Time constant for opening the downward gate or increasing upward/duck effect"),
    ParamSpec::float("Hold", "hold", 10.0, 0.0, 1000.0, 1.0, "ms", "Timing")
        .doc("Minimum open time after trigger"),
    ParamSpec::float(
        "Release", "release", 100.0, 10.0, 2000.0, 5.0, "ms", "Timing",
    )
    .doc("Time constant for closing the downward gate or reducing upward/duck effect"),
    ParamSpec::float("Mix", "mix", 1.0, 0.0, 1.0, 0.01, "%", "Output")
        .scaled(100.0)
        .output()
        .doc("Dry/wet blend"),
    ParamSpec::bool_labeled(
        "Link Channels",
        "link_channels",
        true,
        "Linked",
        "Unlinked",
        "Channels",
    )
    .setup()
    .structural()
    .doc("Stereo-link detector for L/R"),
    ParamSpec::float(
        "Sidechain HPF",
        "sidechain_hpf_hz",
        0.0,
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
        "HPF Order",
        "sidechain_hpf_order",
        0,
        HPF_ORDERS,
        "Sidechain",
    )
    .structural()
    .setup()
    .doc("Sidechain HPF filter order"),
    ParamSpec::choice(
        "Detection",
        "detection_mode",
        0,
        DETECTION_MODES,
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Level detection mode"),
    ParamSpec::bool_labeled(
        "Ext Sidechain",
        "sidechain_external",
        false,
        "On",
        "Off",
        "Sidechain",
    )
    .setup()
    .structural()
    .doc("Use external sidechain input"),
    ParamSpec::float("Range", "range_db", 80.0, 0.0, 120.0, 1.0, "dB", "Dynamics")
        .doc("Maximum downward/duck attenuation; zero uses the finite 240 dB ceiling"),
    ParamSpec::float(
        "Hysteresis",
        "hysteresis_db",
        4.0,
        0.0,
        12.0,
        0.1,
        "dB",
        "Dynamics",
    )
    .doc("Open/close threshold difference"),
    ParamSpec::float("Knee", "knee_db", 0.0, 0.0, 20.0, 0.5, "dB", "Dynamics")
        .doc("Centered transition width; downward opens at upper edge, upward/duck at lower edge"),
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
    ParamSpec::choice("Mode", "mode", 0, MODES, "Dynamics")
        .setup()
        .structural()
        .doc("Downward gate, upward expansion, or above-threshold ducking"),
    ParamSpec::float(
        "Max Boost",
        "max_boost_db",
        12.0,
        0.0,
        24.0,
        0.1,
        "dB",
        "Dynamics",
    )
    .doc("Maximum gain increase in upward mode; zero disables boost"),
];

// ============================================================================
// UI Layout
// ============================================================================

/// Gate: idx 0=threshold, 1=ratio, 2=attack, 3=hold, 4=release, 5=mix, 6=link, `7=sidechain_hpf`,
/// `8=sidechain_hpf_order`, `9=detection_mode`, `10=sidechain_external`,
/// `11=range_db`, `12=hysteresis_db`, `13=knee_db`, `14=lookahead_ms`, 15=mode, `16=max_boost_db`
///
/// Primary gate envelope, range, mix, and attenuation feedback remain together.
/// Ratio, hysteresis, knee, and predictive lookahead are secondary details.
pub const LAYOUT: PluginLayout = PluginLayout {
    config: &[],
    main: &[
        ControlGroup::new(
            "DYNAMICS",
            "DYNAMICS",
            &[
                ControlSpec::selector(15), // mode
                ControlSpec::slider(0),    // threshold
                ControlSpec::slider(11),   // range_db
                ControlSpec::knob(5),      // mix
                ControlSpec::meter(-30.0, 0.0),
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(1.0).keep_visible()),
        ControlGroup::new(
            "TIMING",
            "Timing & lookahead",
            &[
                ControlSpec::slider(2), // attack
                ControlSpec::slider(3), // hold
                ControlSpec::slider(4), // release
                ControlSpec::knob(14),  // lookahead
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.85)),
        ControlGroup::new(
            "RESPONSE",
            "Knee & response",
            &[
                ControlSpec::slider(1),                                              // ratio
                ControlSpec::slider(12), // hysteresis_db
                ControlSpec::slider(13), // knee_db
                ControlSpec::slider(16).enabled_when(ParamCondition::choice(15, 1)), // upward boost
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.5)),
        ControlGroup::new(
            "DETECTOR",
            "Detector & linking",
            &[
                ControlSpec::selector(9), // detection_mode
                ControlSpec::toggle(6),   // link_channels
                ControlSpec::knob(7),     // sidechain_hpf_hz
                ControlSpec::selector(8), // sidechain_hpf_order
                ControlSpec::toggle(10),  // sidechain_external
            ],
        )
        .with_layout(GroupLayoutHints::inferred().priority(0.2)),
    ],
    output: &[],
    tabs: &[],
    visualizations: &[VizSlot::TransferCurve {
        position: VizPosition::BelowGroup("DYNAMICS"),
    }],
    column_constraints: &[ColumnConstraint::main(300.0)],
    dynamic_sections: &[],
};

// ============================================================================
// Serializable Parameter State
// ============================================================================

/// Gate plugin parameters.
///
/// All serde defaults are derived from PARAMS — adding a field here with
/// the correct default function is enough to support old presets that
/// don't have the new field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Params {
    #[serde(default = "d_threshold")]
    pub threshold: f64,
    #[serde(default = "d_ratio")]
    pub ratio: f64,
    #[serde(default = "d_attack")]
    pub attack: f64,
    #[serde(default = "d_hold")]
    pub hold: f64,
    #[serde(default = "d_release")]
    pub release: f64,
    #[serde(default = "d_mix")]
    pub mix: f64,
    #[serde(default = "d_link_channels")]
    pub link_channels: bool,
    #[serde(default = "d_sidechain_hpf_hz")]
    pub sidechain_hpf_hz: f64,
    #[serde(default = "d_sidechain_hpf_order")]
    pub sidechain_hpf_order: String,
    #[serde(default = "d_detection_mode")]
    pub detection_mode: String,
    #[serde(default = "d_sidechain_external")]
    pub sidechain_external: bool,
    #[serde(default = "d_range_db")]
    pub range_db: f64,
    #[serde(default = "d_hysteresis_db")]
    pub hysteresis_db: f64,
    #[serde(default = "d_knee_db")]
    pub knee_db: f64,
    #[serde(default = "d_lookahead_ms")]
    pub lookahead_ms: f64,
    #[serde(default)]
    pub mode: GateMode,
    #[serde(default = "d_max_boost_db")]
    pub max_boost_db: f64,
}

fn d_threshold() -> f64 {
    pk(PARAMS, "threshold").default_f64()
}
fn d_ratio() -> f64 {
    pk(PARAMS, "ratio").default_f64()
}
fn d_attack() -> f64 {
    pk(PARAMS, "attack").default_f64()
}
fn d_hold() -> f64 {
    pk(PARAMS, "hold").default_f64()
}
fn d_release() -> f64 {
    pk(PARAMS, "release").default_f64()
}
fn d_mix() -> f64 {
    pk(PARAMS, "mix").default_f64()
}
fn d_link_channels() -> bool {
    pk(PARAMS, "link_channels").default_bool()
}
fn d_sidechain_hpf_hz() -> f64 {
    pk(PARAMS, "sidechain_hpf_hz").default_f64()
}
fn d_sidechain_hpf_order() -> String {
    HPF_ORDERS[0].to_string()
}
fn d_detection_mode() -> String {
    DETECTION_MODES[0].to_string()
}
fn d_sidechain_external() -> bool {
    pk(PARAMS, "sidechain_external").default_bool()
}
fn d_range_db() -> f64 {
    pk(PARAMS, "range_db").default_f64()
}
fn d_hysteresis_db() -> f64 {
    pk(PARAMS, "hysteresis_db").default_f64()
}
fn d_knee_db() -> f64 {
    pk(PARAMS, "knee_db").default_f64()
}
fn d_lookahead_ms() -> f64 {
    pk(PARAMS, "lookahead_ms").default_f64()
}
fn d_max_boost_db() -> f64 {
    pk(PARAMS, "max_boost_db").default_f64()
}

/// Public default helpers used by `GatePluginParams` so its serde defaults
/// come from the same `PARAMS` array used by `PluginParamDef`.
#[must_use]
pub fn default_threshold_db() -> f32 {
    d_threshold() as f32
}
#[must_use]
pub fn default_ratio() -> f32 {
    d_ratio() as f32
}
#[must_use]
pub fn default_attack_ms() -> f32 {
    d_attack() as f32
}
#[must_use]
pub fn default_hold_ms() -> f32 {
    d_hold() as f32
}
#[must_use]
pub fn default_release_ms() -> f32 {
    d_release() as f32
}
#[must_use]
pub fn default_mix() -> f32 {
    d_mix() as f32
}
#[must_use]
pub fn default_link_channels() -> bool {
    d_link_channels()
}
#[must_use]
pub fn default_sidechain_hpf_hz() -> f32 {
    d_sidechain_hpf_hz() as f32
}
#[must_use]
pub fn default_sidechain_hpf_order() -> String {
    d_sidechain_hpf_order()
}
#[must_use]
pub fn default_detection_mode() -> String {
    d_detection_mode()
}
#[must_use]
pub fn default_sidechain_external() -> bool {
    d_sidechain_external()
}
#[must_use]
pub fn default_range_db() -> f32 {
    d_range_db() as f32
}
#[must_use]
pub fn default_hysteresis_db() -> f32 {
    d_hysteresis_db() as f32
}
#[must_use]
pub fn default_knee_db() -> f32 {
    d_knee_db() as f32
}
#[must_use]
pub fn default_lookahead_ms() -> f32 {
    d_lookahead_ms() as f32
}
/// Returns the default upward boost ceiling in dB.
#[must_use]
pub fn default_max_boost_db() -> f32 {
    d_max_boost_db() as f32
}

impl Default for Params {
    fn default() -> Self {
        Self {
            threshold: d_threshold(),
            ratio: d_ratio(),
            attack: d_attack(),
            hold: d_hold(),
            release: d_release(),
            mix: d_mix(),
            link_channels: d_link_channels(),
            sidechain_hpf_hz: d_sidechain_hpf_hz(),
            sidechain_hpf_order: d_sidechain_hpf_order(),
            detection_mode: d_detection_mode(),
            sidechain_external: d_sidechain_external(),
            range_db: d_range_db(),
            hysteresis_db: d_hysteresis_db(),
            knee_db: d_knee_db(),
            lookahead_ms: d_lookahead_ms(),
            mode: GateMode::default(),
            max_boost_db: d_max_boost_db(),
        }
    }
}

// ============================================================================
// PluginParamDef implementation
// ============================================================================

impl PluginParamDef for Params {
    const PARAMS: &'static [ParamSpec] = PARAMS;
    const LAYOUT: Option<&'static PluginLayout> = Some(&LAYOUT);
    const VERSION: u32 = 1;
    const PLUGIN_TYPE_KEY: &'static str = "gate";

    fn param_value(&self, index: usize) -> Option<f64> {
        match index {
            0 => Some(self.threshold),
            1 => Some(self.ratio),
            2 => Some(self.attack),
            3 => Some(self.hold),
            4 => Some(self.release),
            5 => Some(self.mix),
            6 => Some(if self.link_channels { 1.0 } else { 0.0 }),
            7 => Some(self.sidechain_hpf_hz),
            8 => Some(
                HPF_ORDERS
                    .iter()
                    .position(|&m| m.eq_ignore_ascii_case(&self.sidechain_hpf_order))
                    .unwrap_or(0) as f64,
            ),
            9 => Some(
                DETECTION_MODES
                    .iter()
                    .position(|&m| m.eq_ignore_ascii_case(&self.detection_mode))
                    .unwrap_or(0) as f64,
            ),
            10 => Some(if self.sidechain_external { 1.0 } else { 0.0 }),
            11 => Some(self.range_db),
            12 => Some(self.hysteresis_db),
            13 => Some(self.knee_db),
            14 => Some(self.lookahead_ms),
            15 => Some(self.mode.index() as f64),
            16 => Some(self.max_boost_db),
            _ => None,
        }
    }

    fn set_param_value(&mut self, index: usize, value: f64) {
        match index {
            0 => self.threshold = PARAMS[0].clamp_f64(value),
            1 => self.ratio = PARAMS[1].clamp_f64(value),
            2 => self.attack = PARAMS[2].clamp_f64(value),
            3 => self.hold = PARAMS[3].clamp_f64(value),
            4 => self.release = PARAMS[4].clamp_f64(value),
            5 => self.mix = PARAMS[5].clamp_f64(value),
            6 => self.link_channels = PARAMS[6].clamp_f64(value) > 0.5,
            7 => self.sidechain_hpf_hz = PARAMS[7].clamp_f64(value),
            8 => {
                let idx = value as usize;
                if let Some(&label) = HPF_ORDERS.get(idx) {
                    self.sidechain_hpf_order = label.to_string();
                }
            }
            9 => {
                let idx = value as usize;
                if let Some(&label) = DETECTION_MODES.get(idx) {
                    self.detection_mode = label.to_string();
                }
            }
            10 => self.sidechain_external = PARAMS[10].clamp_f64(value) > 0.5,
            11 => self.range_db = PARAMS[11].clamp_f64(value),
            12 => self.hysteresis_db = PARAMS[12].clamp_f64(value),
            13 => self.knee_db = PARAMS[13].clamp_f64(value),
            14 => self.lookahead_ms = PARAMS[14].clamp_f64(value),
            15 => {
                self.mode = GateMode::from_index(PARAMS[15].clamp_f64(value) as usize)
                    .expect("clamped Gate mode");
            }
            16 => self.max_boost_db = PARAMS[16].clamp_f64(value),
            _ => {}
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use sotf_host::param_specs::UpdateMode;

    #[test]
    fn param_index_coverage() {
        let p = Params::default();
        for i in 0..PARAMS.len() {
            assert!(
                p.param_value(i).is_some(),
                "param_value({i}) returned None"
            );
        }
        assert!(
            p.param_value(PARAMS.len()).is_none(),
            "param_value beyond PARAMS.len() should return None"
        );
    }

    #[test]
    fn roundtrip_serde() {
        let original = Params::default();
        let json = serde_json::to_value(&original).unwrap();
        let restored: Params = serde_json::from_value(json).unwrap();
        assert_eq!(original.threshold, restored.threshold);
        assert_eq!(original.ratio, restored.ratio);
        assert_eq!(original.attack, restored.attack);
        assert_eq!(original.hold, restored.hold);
        assert_eq!(original.release, restored.release);
        assert_eq!(original.mix, restored.mix);
        assert_eq!(original.link_channels, restored.link_channels);
        assert_eq!(original.sidechain_hpf_hz, restored.sidechain_hpf_hz);
        assert_eq!(original.sidechain_hpf_order, restored.sidechain_hpf_order);
        assert_eq!(original.detection_mode, restored.detection_mode);
        assert_eq!(original.sidechain_external, restored.sidechain_external);
        assert_eq!(original.range_db, restored.range_db);
        assert_eq!(original.hysteresis_db, restored.hysteresis_db);
        assert_eq!(original.knee_db, restored.knee_db);
        assert_eq!(original.lookahead_ms, restored.lookahead_ms);
    }

    #[test]
    fn deserialize_empty_json_uses_defaults() {
        let p: Params = serde_json::from_str("{}").unwrap();
        assert_eq!(p.threshold, pk(PARAMS, "threshold").default_f64());
        assert_eq!(p.ratio, pk(PARAMS, "ratio").default_f64());
        assert_eq!(p.attack, pk(PARAMS, "attack").default_f64());
        assert_eq!(p.hold, pk(PARAMS, "hold").default_f64());
        assert_eq!(p.release, pk(PARAMS, "release").default_f64());
        assert_eq!(p.mix, pk(PARAMS, "mix").default_f64());
        assert_eq!(p.link_channels, pk(PARAMS, "link_channels").default_bool());
        assert_eq!(
            p.sidechain_hpf_hz,
            pk(PARAMS, "sidechain_hpf_hz").default_f64()
        );
        assert_eq!(p.sidechain_hpf_order, HPF_ORDERS[0]);
        assert_eq!(p.detection_mode, DETECTION_MODES[0]);
        assert_eq!(
            p.sidechain_external,
            pk(PARAMS, "sidechain_external").default_bool()
        );
        assert_eq!(p.range_db, pk(PARAMS, "range_db").default_f64());
        assert_eq!(p.hysteresis_db, pk(PARAMS, "hysteresis_db").default_f64());
        assert_eq!(p.knee_db, pk(PARAMS, "knee_db").default_f64());
        assert_eq!(p.lookahead_ms, pk(PARAMS, "lookahead_ms").default_f64());
    }

    #[test]
    fn sidechain_hpf_order_requires_structural_rebuild() {
        assert_eq!(
            pk(PARAMS, "sidechain_hpf_order").update_mode,
            UpdateMode::Structural,
            "HPF order changes the detector filter topology and cannot be realtime-automated"
        );
    }

    #[test]
    fn primary_gate_is_pinned_and_timing_has_priority_over_response() {
        use sotf_host::layout_solver::solve_control_groups;
        use sotf_host::plugin_layout::GroupOverflow;

        let dynamics = &LAYOUT.main[0];
        let primary: Vec<_> = dynamics
            .controls
            .iter()
            .filter(|control| control.param_index != usize::MAX)
            .map(|control| control.param_index)
            .collect();
        assert_eq!(primary, vec![15, 0, 11, 5]);
        assert_eq!(dynamics.layout.collapse_priority, 1.0);
        assert_eq!(dynamics.layout.overflow, GroupOverflow::KeepVisible);
        assert!(LAYOUT.main[1].layout.collapse_priority > LAYOUT.main[2].layout.collapse_priority);

        let groups: Vec<_> = LAYOUT.main.iter().collect();
        let solved = solve_control_groups(&groups, 320.0).unwrap();
        assert!(solved.find("DYNAMICS").unwrap().visible());
    }
}

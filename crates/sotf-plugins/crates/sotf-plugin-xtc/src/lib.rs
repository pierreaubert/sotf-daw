//! ============================================================================
//! Crosstalk Cancellation (XTC) Plugin
//! ============================================================================
//!
//! Implements crosstalk cancellation for stereo playback over speakers.
//! This plugin removes acoustic crosstalk to create a binaural-like experience
//! from conventional stereo speakers.
//!
//! Algorithm:
//! 1. Signal Windowing & FFT: Convert to frequency domain (1024 samples, 75% overlap, Hann window)
//! 2. Transfer Functions: Model ipsilateral (direct) and contralateral (crosstalk) paths
//! 3. Inverse with smoothing: Compute regularized inverse filter matrix
//! 4. Apply Filter: Process stereo signal with crosstalk cancellation
//! 5. IFFT & Overlap-Add: Reconstruct time-domain signal
//!
//! Geometry:
//! - d: Distance to speakers (m)
//! - θ: Speaker angle (degrees, typically 30°)
//! - a: Head radius (m, typically 0.0875m)
//!
//! Physical Model:
//! - `l_ipsi`: Same-side path length
//! - `l_contra`: Opposite-side path length
//! - Δt: Time difference between paths
//! - g(f): Head shadowing filter (low-pass)

pub use config::*;

mod config;
mod filters;
#[cfg(feature = "qa")]
pub mod learned_proposal;
pub mod params;
mod reflections;
pub mod validation;

#[path = "lib/apply.rs"]
mod apply;
#[path = "lib/compute.rs"]
mod compute;
#[path = "lib/load.rs"]
mod load;
#[path = "lib/misc.rs"]
mod misc;
#[cfg(test)]
#[path = "lib/realtime_tests.rs"]
mod realtime_tests;
#[cfg(test)]
#[path = "lib/tests.rs"]
mod tests;
#[path = "lib/types.rs"]
mod types;
#[path = "lib/xtc_data.rs"]
mod xtc_data;
#[path = "lib/xtc_plugin.rs"]
mod xtc_plugin;

pub use xtc_data::*;
pub use xtc_plugin::*;

#[cfg(test)]
#[path = "lib/initialize_tests.rs"]
mod initialize_tests;

#[cfg(test)]
#[path = "lib/drain_tests.rs"]
mod drain_tests;
#[cfg(test)]
#[path = "lib/generation_tests.rs"]
mod generation_tests;

#[cfg(test)]
#[path = "lib/bypass_tests.rs"]
mod bypass_tests;

#[cfg(test)]
#[path = "lib/autogain_tests.rs"]
mod autogain_tests;

#[cfg(test)]
#[path = "lib/measured_kemar_tests.rs"]
mod measured_kemar_tests;

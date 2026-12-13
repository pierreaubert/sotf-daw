// ============================================================================
// Channel-based Element Renderer
// ============================================================================
//
// Renders channel-based audio elements by mapping IAMF channel layouts
// to SotF speaker configurations. Handles scalable layers by selecting
// the best matching layer for the target output.

use crate::error::{IamfError, IamfResult};
use crate::renderer::ElementRenderer;
use crate::renderer::scalable::{
    DemixFrame, Role, ScalableFrameParams, W_TABLE, advance_widx, demix_layer, gain_role,
    layout_roles, new_channels, recon_role, substream_order,
};
use crate::types::*;
use sotf_host::speaker_config::SpeakerConfig;
use std::collections::{HashMap, HashSet};

/// IAMF channel order for a given `loudspeaker_layout` (IAMF v1.1.0 §7.3.2,
/// referencing ITU-R BS.2051 system identifiers).
///
/// Each returned `&str` is the canonical IAMF channel label. We then map it
/// to a `SotF` `SpeakerPosition::label` via [`iamf_label_to_sotf`]. Channels
/// with no `SotF` equivalent in the target layout are marked `usize::MAX`.
///
/// Spec channel names:
///   - `L`, `R` — front L/R
///   - `Ls`, `Rs` — surrounds (~±110° for 5.1)
///   - `Lss`, `Rss` — side surrounds (~±90°, 7.1)
///   - `Lrs`, `Rrs` — rear surrounds (~±150°, 7.1)
///   - `Ltf`, `Rtf` — top front (height)
///   - `Ltb`, `Rtb` — top back (height)
///   - `C` — center, `LFE` — sub
fn iamf_channel_labels(layout: IamfChannelLayout) -> &'static [&'static str] {
    match layout {
        IamfChannelLayout::Mono => &["M"],
        IamfChannelLayout::Stereo | IamfChannelLayout::Binaural => &["L", "R"],
        // IAMF 5.1 order: L, R, Ls, Rs, C, LFE
        IamfChannelLayout::Layout5_1 => &["L", "R", "Ls", "Rs", "C", "LFE"],
        // IAMF 5.1.2 order: L, R, Ls, Rs, C, LFE, Ltf, Rtf
        IamfChannelLayout::Layout5_1_2 => &["L", "R", "Ls", "Rs", "C", "LFE", "Ltf", "Rtf"],
        // IAMF 5.1.4 order: L, R, Ls, Rs, C, LFE, Ltf, Rtf, Ltb, Rtb
        IamfChannelLayout::Layout5_1_4 => {
            &["L", "R", "Ls", "Rs", "C", "LFE", "Ltf", "Rtf", "Ltb", "Rtb"]
        }
        // IAMF 7.1 order: L, R, Lss, Rss, Lrs, Rrs, C, LFE
        IamfChannelLayout::Layout7_1 => &["L", "R", "Lss", "Rss", "Lrs", "Rrs", "C", "LFE"],
        IamfChannelLayout::Layout7_1_2 => &[
            "L", "R", "Lss", "Rss", "Lrs", "Rrs", "C", "LFE", "Ltf", "Rtf",
        ],
        IamfChannelLayout::Layout7_1_4 => &[
            "L", "R", "Lss", "Rss", "Lrs", "Rrs", "C", "LFE", "Ltf", "Rtf", "Ltb", "Rtb",
        ],
        // 3.1.2: L, R, C, LFE, Ltf, Rtf (per IAMF informative annex)
        IamfChannelLayout::Layout3_1_2 => &["L", "R", "C", "LFE", "Ltf", "Rtf"],
    }
}

/// Map an IAMF channel label to the canonical `SotF` `SpeakerPosition::label`.
/// Returns `None` if the IAMF label has no fixed `SotF` equivalent.
fn iamf_label_to_sotf(label: &str) -> Option<&'static str> {
    match label {
        "L" => Some("L"),
        "R" => Some("R"),
        "M" => Some("M"),
        "C" => Some("C"),
        "LFE" => Some("LFE"),
        // 5.1 surrounds (~±110°) match SotF SL/SR in CONFIG_5_1.
        "Ls" => Some("SL"),
        "Rs" => Some("SR"),
        // 7.1 side surrounds (~±90°) match SotF SL/SR in CONFIG_7_1.
        "Lss" => Some("SL"),
        "Rss" => Some("SR"),
        // 7.1 rear surrounds (~±150°) match SotF BL/BR.
        "Lrs" => Some("BL"),
        "Rrs" => Some("BR"),
        // Heights.
        "Ltf" => Some("TFL"),
        "Rtf" => Some("TFR"),
        "Ltb" => Some("TBL"),
        "Rtb" => Some("TBR"),
        _ => None,
    }
}

/// Build the IAMF → `SotF` channel permutation. `channel_map[iamf_ch] = sotf_ch`
/// or `usize::MAX` when no target speaker matches.
///
/// Channels in the IAMF stream that have no matching target speaker (e.g. a
/// rear surround when targeting 5.1) are marked unmatched. Stereo content
/// rendered to 5.1 routes L→FL(idx 0) and R→FR(idx 1).
fn build_channel_map(layout: IamfChannelLayout, target: &SpeakerConfig) -> Vec<usize> {
    let labels = iamf_channel_labels(layout);
    let mut map = Vec::with_capacity(labels.len());
    for &iamf_label in labels {
        let mapped = iamf_label_to_sotf(iamf_label).and_then(|target_label| {
            // Direct match on SotF label first.
            if let Some(sp) = target.speakers.iter().find(|s| s.label == target_label) {
                return Some(sp.channel);
            }
            // Fallback: SotF uses "FL"/"FR" in surround configs and plain
            // "L"/"R" in stereo. Translate.
            let alias = match target_label {
                "L" => Some("FL"),
                "R" => Some("FR"),
                "FL" => Some("L"),
                "FR" => Some("R"),
                "M" => Some("L"), // mono → front-left of stereo target
                _ => None,
            };
            alias
                .and_then(|a| target.speakers.iter().find(|s| s.label == a))
                .map(|sp| sp.channel)
        });
        map.push(mapped.unwrap_or(usize::MAX));
    }
    map
}

/// Renders channel-based IAMF elements to the target speaker layout.
pub struct ChannelRenderer {
    /// Selected layer channel count (for diagnostics)
    _layer_channels: usize,
    /// Number of substreams to decode for this layer
    substreams_for_layer: usize,
    /// Coupled substreams for this layer
    coupled_for_layer: usize,
    /// Output channel count
    output_channels: usize,
    /// Channel mapping from element to output layout.
    /// `channel_map`[`element_ch`] = `output_ch` (or `usize::MAX` to discard)
    channel_map: Vec<usize>,
    /// Stereo fallback coefficients in IAMF 5.1 channel order.
    stereo_downmix: Option<(usize, usize, Vec<[f32; 2]>)>,
    /// Scalable reconstruction state (Gain → De-mixer → Recon Gain).
    /// `None` for single-layer elements, which route discretely.
    scalable: Option<ScalableState>,
}

/// One channel group (layer) of a scalable element.
struct ScalableGroup {
    layout: IamfChannelLayout,
    /// Mixed-channel roles in substream order.
    mixed_roles: Vec<Role>,
    substream_count: usize,
    coupled_count: usize,
    gain_flags: u8,
    gain_db: f32,
}

/// §7.2 reconstruction state for a multi-layer channel element.
struct ScalableState {
    groups: Vec<ScalableGroup>,
    first_layout: IamfChannelLayout,
    /// Layouts of layers 0..=best, for de-mixer eligibility scans.
    layouts: Vec<IamfChannelLayout>,
    target_roles: Vec<Role>,
    olen: usize,
    default_mode: u8,
    default_w: Option<u8>,
    // Runtime state:
    widx: i32,
    w: f32,
    params: crate::types::DmixParams,
    saw_dmix_block: bool,
    smoothers: HashMap<Role, crate::renderer::scalable::ReconSmoother>,
    pending: ScalableFrameParams,
}

impl ScalableState {
    fn new(
        config: &ScalableChannelConfig,
        best_layer_idx: usize,
        olen: usize,
        default_mode: u8,
        default_w: Option<u8>,
    ) -> IamfResult<Self> {
        let mut groups = Vec::with_capacity(best_layer_idx + 1);
        let mut layouts = Vec::with_capacity(best_layer_idx + 1);
        let mut prev: Option<IamfChannelLayout> = None;
        for layer in &config.layers[..=best_layer_idx] {
            let cur = layer.loudspeaker_layout;
            let ordered = substream_order(&new_channels(prev, cur));
            let expect = layer.coupled_substream_count as usize * 2
                + (layer.substream_count as usize)
                    .saturating_sub(layer.coupled_substream_count as usize);
            if ordered.len() != expect {
                return Err(IamfError::ParseError(format!(
                    "Layer {cur:?}: {sub} substreams ({coupled} coupled) deliver {expect} channels but the layout step needs {}",
                    ordered.len(),
                    sub = layer.substream_count,
                    coupled = layer.coupled_substream_count,
                )));
            }
            groups.push(ScalableGroup {
                layout: cur,
                mixed_roles: ordered,
                substream_count: layer.substream_count as usize,
                coupled_count: layer.coupled_substream_count as usize,
                gain_flags: layer.output_gain_flags,
                gain_db: layer.output_gain_db,
            });
            layouts.push(cur);
            prev = Some(cur);
        }
        let first_layout = layouts[0];
        let target_roles = layout_roles(layouts[best_layer_idx]).to_vec();
        let params = crate::types::DmixParams::for_mode(default_mode).ok_or_else(|| {
            IamfError::ParseError(format!("Reserved default dmixp_mode {default_mode}"))
        })?;
        let w = default_w
            .map_or(0.0, |w| W_TABLE[(w.min(10)) as usize]);
        Ok(Self {
            groups,
            first_layout,
            layouts,
            target_roles,
            olen,
            default_mode,
            default_w,
            widx: 0,
            w,
            params,
            saw_dmix_block: false,
            smoothers: HashMap::new(),
            pending: ScalableFrameParams::default(),
        })
    }
}

impl ChannelRenderer {
    pub fn new(config: &ScalableChannelConfig, target: &SpeakerConfig) -> IamfResult<Self> {
        if config.layers.is_empty() {
            return Err(IamfError::ParseError("No channel layers".into()));
        }

        // Select the best layer: the highest layer whose channel count <= target
        let target_channels = target.total_channels;
        let mut best_layer_idx = 0;
        for (i, layer) in config.layers.iter().enumerate() {
            if layer.loudspeaker_layout.channel_count() <= target_channels {
                best_layer_idx = i;
            }
        }

        let layer = &config.layers[best_layer_idx];
        let layer_channels = layer.loudspeaker_layout.channel_count();

        // Count total substreams up to and including this layer
        let mut substreams_for_layer = 0;
        let mut coupled_for_layer = 0;
        for l in &config.layers[..=best_layer_idx] {
            substreams_for_layer += l.substream_count as usize;
            coupled_for_layer += l.coupled_substream_count as usize;
        }

        // Map IAMF channel order (per spec) to SotF speaker indices.
        let channel_map = build_channel_map(layer.loudspeaker_layout, target);
        let stereo_downmix = if layer.loudspeaker_layout == IamfChannelLayout::Layout5_1
            && target.total_channels == 2
        {
            let left = target
                .speakers
                .iter()
                .find(|speaker| speaker.label == "L" || speaker.label == "FL");
            let right = target
                .speakers
                .iter()
                .find(|speaker| speaker.label == "R" || speaker.label == "FR");
            match (left, right) {
                (Some(left), Some(right)) => {
                    // libiamf's 5.1 to stereo loudspeaker render uses 0.707
                    // for center and same-side surrounds and omits LFE.
                    let c = 0.707;
                    Some((
                        left.channel,
                        right.channel,
                        vec![
                            [1.0, 0.0],
                            [0.0, 1.0],
                            [c, 0.0],
                            [0.0, c],
                            [c, c],
                            [0.0, 0.0],
                        ],
                    ))
                }
                _ => None,
            }
        } else {
            None
        };
        if stereo_downmix.is_none() && channel_map.contains(&usize::MAX) {
            return Err(IamfError::ParseError(format!(
                "IAMF {:?} cannot be mapped to the requested speaker layout without dropping channels",
                layer.loudspeaker_layout
            )));
        }
        debug_assert_eq!(
            channel_map.len(),
            layer_channels,
            "channel_map length must match IAMF layer channel count"
        );

        // Multi-layer elements reconstruct through the §7.2 pipeline;
        // single layers route discretely. Codec overlap and element
        // demixing defaults are refined by `create_renderer` via the
        // setters below; the fallbacks here are spec defaults.
        let scalable = if config.layers.len() > 1 {
            Some(ScalableState::new(config, best_layer_idx, 64, 0, None)?)
        } else {
            None
        };

        Ok(Self {
            _layer_channels: layer_channels,
            substreams_for_layer,
            coupled_for_layer,
            output_channels: target_channels,
            channel_map,
            stereo_downmix,
            scalable,
        })
    }

    /// Refine the recon-gain overlap length from the stream codec
    /// (60 for Opus, 64 for AAC; §7.2.3).
    pub fn set_recon_overlap(&mut self, olen: usize) {
        if let Some(state) = self.scalable.as_mut() {
            state.olen = olen.max(1);
        }
    }

    /// Install the element's default demixing mode/weight, applied until
    /// per-frame `DemixingInfo` blocks arrive.
    pub fn set_default_demixing(&mut self, mode: u8, w: Option<u8>) -> IamfResult<()> {
        let Some(state) = self.scalable.as_mut() else {
            return Ok(());
        };
        state.params = crate::types::DmixParams::for_mode(mode)
            .ok_or_else(|| IamfError::ParseError(format!("Reserved default dmixp_mode {mode}")))?;
        state.default_mode = mode;
        state.default_w = w;
        state.w = w.map_or(0.0, |w| W_TABLE[(w.min(10)) as usize]);
        state.widx = 0;
        Ok(())
    }

    /// Push per-frame demixing/recon parameters for the next `render` call.
    pub fn push_frame_params(&mut self, params: ScalableFrameParams) {
        if let Some(state) = self.scalable.as_mut() {
            state.pending = params;
        }
    }

    /// Clear reconstruction state (seek): moving averages, wIdx, pending.
    pub fn reset_scalable_state(&mut self) {
        if let Some(state) = self.scalable.as_mut() {
            state.smoothers.clear();
            state.widx = 0;
            state.saw_dmix_block = false;
            state.pending = ScalableFrameParams::default();
            if let Some(params) = crate::types::DmixParams::for_mode(state.default_mode) {
                state.params = params;
            }
            state.w = state
                .default_w
                .map_or(0.0, |w| W_TABLE[(w.min(10)) as usize]);
        }
    }

    /// Render through the §7.2 Gain → De-mixer → Recon Gain pipeline.
    fn render_scalable(
        &mut self,
        substream_pcm: &[Vec<f32>],
        output: &mut [f32],
        num_frames: usize,
    ) -> IamfResult<()> {
        let out_len = num_frames * self.output_channels;
        if output.len() < out_len {
            return Err(IamfError::ParseError(format!(
                "Output buffer too small: need {out_len} samples, got {}",
                output.len()
            )));
        }
        output[..out_len].fill(0.0);

        let state = self.scalable.as_mut().ok_or_else(|| {
            IamfError::ParseError("Scalable render without scalable state".into())
        })?;

        // 1. Demultiplex delivered substreams into role buffers.
        let mut buffers: HashMap<Role, Vec<f32>> = HashMap::new();
        let mut ss_base = 0;
        for group in &state.groups {
            for s in 0..group.substream_count {
                let pcm = substream_pcm.get(ss_base + s).ok_or_else(|| {
                    IamfError::ParseError("Missing substream for scalable group".into())
                })?;
                let is_coupled = s < group.coupled_count;
                let nch = if is_coupled { 2 } else { 1 };
                // Role offset within the group: coupled pairs pack 2.
                let mut role_off = 0;
                for q in 0..s {
                    role_off += if q < group.coupled_count { 2 } else { 1 };
                }
                for ch in 0..nch {
                    let role = group.mixed_roles[role_off + ch];
                    let mut buf = Vec::with_capacity(num_frames);
                    for frame in 0..num_frames {
                        let idx = frame * nch + ch;
                        buf.push(pcm.get(idx).copied().unwrap_or(0.0));
                    }
                    buffers.insert(role, buf);
                }
            }
            ss_base += group.substream_count;
        }

        // Apply base layer (layer 0) output_gain (§7.2.1) before layer 1 demixing.
        let mut output_gained: HashSet<Role> = HashSet::new();
        if let Some(base_group) = state.groups.first() {
            apply_layer_output_gain(base_group, &mut buffers, &mut output_gained);
        }

        // 2. Resolve this frame's de-mixer scalars.
        if let Some(mode) = state.pending.dmix_mode {
            state.params = crate::types::DmixParams::for_mode(mode)
                .ok_or_else(|| IamfError::ParseError(format!("Reserved dmixp_mode {mode}")))?;
            state.widx = advance_widx(state.widx, state.params.w_offset);
            state.w = W_TABLE[state.widx as usize];
            state.saw_dmix_block = true;
        }
        let frame = DemixFrame {
            params: state.params,
            w: state.w,
        };

        // 3. Reconstruct each layer step and apply per-layer Recon Gain (§7.2.3)
        // immediately after that layer's channels are reconstructed so downstream
        // layers consume recon-gain-corrected inputs.
        let first = state.first_layout;
        let layouts = state.layouts.clone();
        let target_roles = state.target_roles.clone();
        let recon_layers = std::mem::take(&mut state.pending.recon_layers);
        let olen = state.olen;
        let mut seen: HashSet<Role> = HashSet::new();
        for (i, target) in layouts.iter().enumerate().skip(1) {
            demix_layer(
                &mut buffers,
                first,
                &layouts[..i],
                *target,
                &frame,
                num_frames,
            )?;
            if let Some(layer_recon) = recon_layers.get(i) {
                for &(bit, gain) in layer_recon {
                    let Some(role) = recon_role(*target, bit) else {
                        return Err(IamfError::ParseError(format!(
                            "Recon gain flag bit {bit} outside layer layout {target:?}"
                        )));
                    };
                    seen.insert(role);
                    let Some(buf) = buffers.get_mut(&role) else {
                        return Err(IamfError::ParseError(format!(
                            "Recon gain for absent channel {role:?}"
                        )));
                    };
                    let smoother = state
                        .smoothers
                        .entry(role)
                        .or_insert_with(|| crate::renderer::scalable::ReconSmoother::new(olen));
                    smoother.apply(buf, gain);
                }
            }
            // Apply this layer's output_gain (§7.2.1) after its channels have
            // been reconstructed (e.g. Sl5/Sr5 in Stereo -> 5.1 -> 7.1, R2 in
            // Mono -> Stereo -> 5.1, L3/R3 in Stereo -> 3.1.2 -> 5.1.2, Hl/Hr
            // in 3.1.2 -> 5.1.2 -> 5.1.4) and before the next layer demixes
            // from them.
            if let Some(group) = state.groups.get(i) {
                apply_layer_output_gain(group, &mut buffers, &mut output_gained);
            }
        }
        // Advance any active smoother whose bit was absent this frame toward
        // unity (1.0) so smoothers never freeze at a stale gain.
        for (&role, smoother) in &mut state.smoothers {
            if !seen.contains(&role)
                && let Some(buf) = buffers.get_mut(&role)
            {
                smoother.apply(buf, 1.0);
            }
        }
        state.pending = ScalableFrameParams::default();

        // 4. Route target roles to the output layout.
        for (i, role) in target_roles.iter().enumerate() {
            let buf = buffers.get(role).ok_or_else(|| {
                IamfError::ParseError(format!("Missing reconstructed channel {role:?}"))
            })?;
            if let Some((left, right, gains)) = &self.stereo_downmix {
                for frame in 0..num_frames {
                    let sample = buf.get(frame).copied().unwrap_or(0.0);
                    output[frame * self.output_channels + left] += sample * gains[i][0];
                    output[frame * self.output_channels + right] += sample * gains[i][1];
                }
            } else if i < self.channel_map.len() {
                let out_ch = self.channel_map[i];
                if out_ch < self.output_channels {
                    for frame in 0..num_frames {
                        output[frame * self.output_channels + out_ch] +=
                            buf.get(frame).copied().unwrap_or(0.0);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Apply a scalable layer's §7.2.1 `output_gain` to every role flagged in its
/// 6-bit MSB-first `output_gain_flags` (bit 5 = `gain_role` 0 .. bit 0 = `gain_role` 5),
/// tracking applied roles so no channel is gained twice.
fn apply_layer_output_gain(
    group: &ScalableGroup,
    buffers: &mut HashMap<Role, Vec<f32>>,
    applied: &mut HashSet<Role>,
) {
    if group.gain_flags == 0 {
        return;
    }
    let gain_lin = 10.0f32.powf(group.gain_db / 20.0);
    for bit in 0..6u32 {
        if group.gain_flags & (1 << (5 - bit)) != 0
            && let Some(role) = gain_role(group.layout, bit)
            && applied.insert(role)
            && let Some(buf) = buffers.get_mut(&role)
        {
            for sample in buf.iter_mut() {
                *sample *= gain_lin;
            }
        }
    }
}

impl ElementRenderer for ChannelRenderer {
    fn set_frame_params(&mut self, params: ScalableFrameParams) {
        self.push_frame_params(params);
    }

    fn reset_state(&mut self) {
        self.reset_scalable_state();
    }

    fn render(
        &mut self,
        substream_pcm: &[Vec<f32>],
        output: &mut [f32],
        num_frames: usize,
    ) -> IamfResult<()> {
        if self.scalable.is_some() {
            return self.render_scalable(substream_pcm, output, num_frames);
        }
        // Clear output
        let out_len = num_frames * self.output_channels;
        if output.len() < out_len {
            return Err(IamfError::ParseError(format!(
                "Output buffer too small: need {out_len} samples, got {}",
                output.len()
            )));
        }
        output[..out_len].fill(0.0);

        // Reassemble substreams into element channels
        // Coupled substreams produce 2 channels, uncoupled produce 1
        let mut element_ch = 0;

        for (ss_idx, pcm) in substream_pcm
            .iter()
            .enumerate()
            .take(self.substreams_for_layer)
        {
            let is_coupled = ss_idx < self.coupled_for_layer;
            let ss_channels = if is_coupled { 2 } else { 1 };

            for frame in 0..num_frames {
                for ch in 0..ss_channels {
                    let src_idx = frame * ss_channels + ch;
                    if src_idx < pcm.len() && element_ch + ch < self.channel_map.len() {
                        let index = element_ch + ch;
                        if let Some((left, right, gains)) = &self.stereo_downmix {
                            output[frame * self.output_channels + left] +=
                                pcm[src_idx] * gains[index][0];
                            output[frame * self.output_channels + right] +=
                                pcm[src_idx] * gains[index][1];
                        } else {
                            let out_ch = self.channel_map[index];
                            if out_ch < self.output_channels {
                                output[frame * self.output_channels + out_ch] += pcm[src_idx];
                            }
                        }
                    }
                }
            }
            element_ch += ss_channels;
        }

        Ok(())
    }

    fn output_channels(&self) -> usize {
        self.output_channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sotf_host::speaker_config::get_speaker_config;

    #[test]
    fn test_channel_renderer_stereo_to_5_1() {
        let config = ScalableChannelConfig {
            num_layers: 1,
            layers: vec![ChannelLayer {
                loudspeaker_layout: IamfChannelLayout::Stereo,
                output_gain_is_present: false,
                recon_gain_is_present: false,
                substream_count: 1,
                coupled_substream_count: 1,
                output_gain_flags: 0,
                output_gain_db: 0.0,
            }],
        };

        let target = get_speaker_config("5.1").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();
        assert_eq!(renderer.output_channels(), 6);

        // Render one frame of stereo (coupled substream = 2 channels)
        let substream_pcm = vec![vec![0.5_f32, -0.5]]; // L=0.5, R=-0.5
        let mut output = vec![0.0_f32; 6];
        renderer.render(&substream_pcm, &mut output, 1).unwrap();

        // First two output channels should have the stereo content
        assert!((output[0] - 0.5).abs() < 1e-6); // L
        assert!((output[1] - (-0.5)).abs() < 1e-6); // R
        // Other channels should be silent
        assert!(output[2].abs() < 1e-6);
    }

    /// 5.1 channel-map correctness: IAMF order is (L,R,Ls,Rs,C,LFE), `SotF` 5.1
    /// is (FL,FR,C,LFE,SL,SR). The permutation must place each IAMF channel
    /// in the right `SotF` slot.
    #[test]
    fn channel_map_5_1_permutes_correctly() {
        let target = get_speaker_config("5.1").unwrap();
        let map = build_channel_map(IamfChannelLayout::Layout5_1, target);
        // IAMF: [L, R, Ls, Rs, C, LFE] -> SotF: [0(FL), 1(FR), 4(SL), 5(SR), 2(C), 3(LFE)]
        assert_eq!(map, vec![0, 1, 4, 5, 2, 3], "5.1 IAMF->SotF map");
    }

    /// End-to-end render test: a 5.1 layer where each IAMF channel carries a
    /// distinct marker sample. Output must place each marker at the right
    /// `SotF` speaker slot.
    #[test]
    fn render_5_1_routes_each_channel_to_correct_speaker() {
        let config = ScalableChannelConfig {
            num_layers: 1,
            layers: vec![ChannelLayer {
                loudspeaker_layout: IamfChannelLayout::Layout5_1,
                output_gain_is_present: false,
                recon_gain_is_present: false,
                // 4 substreams: 2 coupled (LR, LsRs) + 2 mono (C, LFE) = 6 ch
                substream_count: 4,
                coupled_substream_count: 2,
                output_gain_flags: 0,
                output_gain_db: 0.0,
            }],
        };
        let target = get_speaker_config("5.1").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();

        // Markers per IAMF channel: L=1, R=2, Ls=3, Rs=4, C=5, LFE=6.
        // Coupled substreams are interleaved as [L,R, L,R, ...] per frame.
        // We use 1 frame.
        let ss_lr = vec![1.0_f32, 2.0]; // IAMF L, IAMF R
        let ss_ls_rs = vec![3.0_f32, 4.0]; // IAMF Ls, IAMF Rs
        let ss_c = vec![5.0_f32]; // IAMF C
        let ss_lfe = vec![6.0_f32]; // IAMF LFE

        let mut output = vec![0.0_f32; 6];
        renderer
            .render(&[ss_lr, ss_ls_rs, ss_c, ss_lfe], &mut output, 1)
            .unwrap();

        // SotF 5.1 indices: FL=0, FR=1, C=2, LFE=3, SL=4, SR=5.
        assert!((output[0] - 1.0).abs() < 1e-6, "FL should be IAMF L");
        assert!((output[1] - 2.0).abs() < 1e-6, "FR should be IAMF R");
        assert!((output[2] - 5.0).abs() < 1e-6, "C should be IAMF C");
        assert!((output[3] - 6.0).abs() < 1e-6, "LFE should be IAMF LFE");
        assert!((output[4] - 3.0).abs() < 1e-6, "SL should be IAMF Ls");
        assert!((output[5] - 4.0).abs() < 1e-6, "SR should be IAMF Rs");
    }

    #[test]
    fn render_5_1_to_stereo_keeps_center_and_surrounds() {
        let config = ScalableChannelConfig {
            num_layers: 1,
            layers: vec![ChannelLayer {
                loudspeaker_layout: IamfChannelLayout::Layout5_1,
                output_gain_is_present: false,
                recon_gain_is_present: false,
                substream_count: 4,
                coupled_substream_count: 2,
                output_gain_flags: 0,
                output_gain_db: 0.0,
            }],
        };
        let target = get_speaker_config("2.0").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();
        let c = 0.707;
        let expected = [
            [1.0, 0.0],
            [0.0, 1.0],
            [c, 0.0],
            [0.0, c],
            [c, c],
            [0.0, 0.0],
        ];
        for (index, wanted) in expected.into_iter().enumerate() {
            let mut streams = vec![vec![0.0; 2], vec![0.0; 2], vec![0.0], vec![0.0]];
            match index {
                0..=1 => streams[0][index] = 1.0,
                2..=3 => streams[1][index - 2] = 1.0,
                4 => streams[2][0] = 1.0,
                _ => streams[3][0] = 1.0,
            }
            let mut output = [0.0; 2];
            renderer.render(&streams, &mut output, 1).unwrap();
            assert_eq!(output, wanted, "IAMF source channel {index}");
        }
    }

    /// 7.1 channel-map correctness: IAMF (L,R,Lss,Rss,Lrs,Rrs,C,LFE) ->
    /// `SotF` 7.1 (FL,FR,C,LFE,SL,SR,BL,BR).
    #[test]
    fn channel_map_7_1_permutes_correctly() {
        let target = get_speaker_config("7.1").unwrap();
        let map = build_channel_map(IamfChannelLayout::Layout7_1, target);
        // IAMF idx -> SotF channel:
        //   0 L   -> 0 FL
        //   1 R   -> 1 FR
        //   2 Lss -> 4 SL
        //   3 Rss -> 5 SR
        //   4 Lrs -> 6 BL
        //   5 Rrs -> 7 BR
        //   6 C   -> 2 C
        //   7 LFE -> 3 LFE
        assert_eq!(map, vec![0, 1, 4, 5, 6, 7, 2, 3]);
    }

    /// Stereo IAMF rendered to 5.1 must place L→FL, R→FR and leave the rest
    /// silent (regression for the original identity-map bug).
    #[test]
    fn channel_map_stereo_to_5_1_only_fills_l_r() {
        let target = get_speaker_config("5.1").unwrap();
        let map = build_channel_map(IamfChannelLayout::Stereo, target);
        assert_eq!(map, vec![0, 1]);
    }

    #[test]
    fn iamf_label_to_sotf_unknown_returns_none() {
        assert!(iamf_label_to_sotf("Unknown").is_none());
        assert!(iamf_label_to_sotf("X").is_none());
    }

    #[test]
    fn channel_map_drops_unknown_labels() {
        // A layout with known + unknown channels would map unknown to MAX,
        // but all current layouts use only known labels. Test via Binaural
        // which is Stereo-equivalent.
        let target = get_speaker_config("2.0").unwrap();
        let map = build_channel_map(IamfChannelLayout::Binaural, target);
        assert_eq!(map, vec![0, 1]);
    }

    #[test]
    fn channel_renderer_empty_layers_errors() {
        let config = ScalableChannelConfig {
            num_layers: 0,
            layers: vec![],
        };
        let target = get_speaker_config("5.1").unwrap();
        assert!(ChannelRenderer::new(&config, target).is_err());
    }

    #[test]
    fn channel_renderer_mono_to_stereo() {
        let config = ScalableChannelConfig {
            num_layers: 1,
            layers: vec![ChannelLayer {
                loudspeaker_layout: IamfChannelLayout::Mono,
                output_gain_is_present: false,
                recon_gain_is_present: false,
                substream_count: 1,
                coupled_substream_count: 0,
                output_gain_flags: 0,
                output_gain_db: 0.0,
            }],
        };

        let target = get_speaker_config("2.0").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();
        // Mono substream: 1 channel, 1 frame at amplitude 0.75
        let substream_pcm = vec![vec![0.75_f32]];
        let mut output = vec![0.0_f32; 2];
        renderer.render(&substream_pcm, &mut output, 1).unwrap();

        // Mono maps to L (front-left alias) in stereo target.
        assert!((output[0] - 0.75).abs() < 1e-6);
        assert!(output[1].abs() < 1e-6);
    }

    #[test]
    fn channel_renderer_scalable_picks_best_layer() {
        // Two layers: stereo base + 5.1 enhancement. Target is 5.1 so we
        // should select the 5.1 layer.
        let config = ScalableChannelConfig {
            num_layers: 2,
            layers: vec![
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Stereo,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 1,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout5_1,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    // Enhancement layers carry only new channels: one
                    // coupled surround pair + C + LFE (§3.6.3.2/§3.6.3.3).
                    substream_count: 3,
                    coupled_substream_count: 1,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
            ],
        };

        let target = get_speaker_config("5.1").unwrap();
        let renderer = ChannelRenderer::new(&config, target).unwrap();
        assert_eq!(renderer.output_channels(), 6);
    }

    #[test]
    fn channel_renderer_downgrades_layer_for_small_target() {
        // 5.1 layer available but target is stereo: should pick stereo.
        let config = ScalableChannelConfig {
            num_layers: 2,
            layers: vec![
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Stereo,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 1,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout5_1,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 4,
                    coupled_substream_count: 2,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
            ],
        };

        let target = get_speaker_config("2.0").unwrap();
        let renderer = ChannelRenderer::new(&config, target).unwrap();
        assert_eq!(renderer.output_channels(), 2);
    }

    #[test]
    fn channel_renderer_rejects_short_output_buffer() {
        // Same short-buffer contract as the other renderers: ParseError,
        // not a slicing panic.
        let config = ScalableChannelConfig {
            num_layers: 1,
            layers: vec![ChannelLayer {
                loudspeaker_layout: IamfChannelLayout::Stereo,
                output_gain_is_present: false,
                recon_gain_is_present: false,
                substream_count: 1,
                coupled_substream_count: 1,
                output_gain_flags: 0,
                output_gain_db: 0.0,
            }],
        };

        let target = get_speaker_config("5.1").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();

        let substream_pcm = vec![vec![0.5_f32, -0.5]];
        // One 5.1 frame needs 6 samples; provide only 3.
        let mut output = vec![0.0_f32; 3];
        let err = renderer.render(&substream_pcm, &mut output, 1).unwrap_err();
        assert!(
            matches!(err, IamfError::ParseError(_)),
            "short output buffer must be a ParseError, got {err:?}"
        );
    }

    #[test]
    fn scalable_output_gain_applies_to_demixed_intermediate_layer_channels() {
        // 1. Stereo -> 5.1 -> 7.1 with output_gain on Layer 0 (L2/R2) and Layer 1 (Sl5/Sr5).
        // Mode 0: alpha = 1.0, beta = 1.0, delta = 0.866.
        let params = DmixParams::for_mode(0).unwrap();
        let g0_db = 3.0_f32;
        let g1_db = 6.0_f32;
        let g0 = 10.0_f32.powf(g0_db / 20.0);
        let g1 = 10.0_f32.powf(g1_db / 20.0);

        let (l5, r5, c, lfe) = (0.4_f32, -0.2_f32, 0.2_f32, 0.05_f32);
        let (sl7, sr7, bl7, br7) = (0.2_f32, 0.1_f32, 0.3_f32, -0.15_f32);

        // Encoder 7.1 -> 5.1 downmix + Layer 1 attenuation (inverted by Layer 1 output_gain).
        let sl5_raw = params.alpha * sl7 + params.beta * bl7;
        let sr5_raw = params.alpha * sr7 + params.beta * br7;
        let sl5_coded = sl5_raw / g1;
        let sr5_coded = sr5_raw / g1;

        // Encoder 5.1 -> Stereo downmix + Layer 0 attenuation (inverted by Layer 0 output_gain).
        let l3 = l5 + params.delta * sl5_coded;
        let r3 = r5 + params.delta * sr5_coded;
        let l2_coded = (l3 + 0.707 * c) / g0;
        let r2_coded = (r3 + 0.707 * c) / g0;

        let config = ScalableChannelConfig {
            num_layers: 3,
            layers: vec![
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Stereo,
                    output_gain_is_present: true,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 1,
                    output_gain_flags: 0x30, // L2 (bit 0 -> 0x20) | R2 (bit 1 -> 0x10)
                    output_gain_db: g0_db,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout5_1,
                    output_gain_is_present: true,
                    recon_gain_is_present: false,
                    substream_count: 3,
                    coupled_substream_count: 1,
                    output_gain_flags: 0x0C, // Sl5 (bit 2 -> 0x08) | Sr5 (bit 3 -> 0x04)
                    output_gain_db: g1_db,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout7_1,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 1,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
            ],
        };

        let target = get_speaker_config("7.1").unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();
        renderer.set_default_demixing(0, None).unwrap();

        let substreams = vec![
            vec![l2_coded, r2_coded], // Layer 0: Stereo (coupled)
            vec![l5, r5],             // Layer 1: L5/R5 (coupled)
            vec![c],                  // Layer 1: C
            vec![lfe],                // Layer 1: LFE
            vec![sl7, sr7],           // Layer 2: Sl7/Sr7 (coupled)
        ];
        // SotF 7.1 order: FL=0, FR=1, C=2, LFE=3, SL=4, SR=5, BL=6, BR=7
        let mut output = vec![0.0_f32; 8];
        renderer.render(&substreams, &mut output, 1).unwrap();

        assert!((output[0] - l5).abs() < 1e-4, "FL: got {}", output[0]);
        assert!((output[1] - r5).abs() < 1e-4, "FR: got {}", output[1]);
        assert!((output[2] - c).abs() < 1e-4, "C: got {}", output[2]);
        assert!((output[3] - lfe).abs() < 1e-4, "LFE: got {}", output[3]);
        assert!((output[4] - sl7).abs() < 1e-4, "SL: got {}", output[4]);
        assert!((output[5] - sr7).abs() < 1e-4, "SR: got {}", output[5]);
        assert!(
            (output[6] - bl7).abs() < 1e-4,
            "BL7 must reflect Layer 1 output_gain on demixed Sl5: expected {bl7}, got {}",
            output[6]
        );
        assert!(
            (output[7] - br7).abs() < 1e-4,
            "BR7 must reflect Layer 1 output_gain on demixed Sr5: expected {br7}, got {}",
            output[7]
        );

        // 2. Mono -> Stereo -> 5.1 with output_gain on Layer 1 (L2/R2):
        //    L2 is delivered directly while R2 is demixed via S1to2; L2 must not be
        //    gained before S1to2 (nor double-gained), and R2 must be gained after S1to2.
        let (sl5, sr5) = (0.25_f32, -0.35_f32);
        let l2_raw = l5 + params.delta * sl5 + 0.707 * c;
        let r2_raw = r5 + params.delta * sr5 + 0.707 * c;
        let l2_att = l2_raw / g1;
        let r2_att = r2_raw / g1;
        let mono_raw = f32::midpoint(l2_att, r2_att);

        let mono_config = ScalableChannelConfig {
            num_layers: 3,
            layers: vec![
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Mono,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 0,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Stereo,
                    output_gain_is_present: true,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 0,
                    output_gain_flags: 0x30, // L2 | R2
                    output_gain_db: g1_db,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout5_1,
                    output_gain_is_present: false,
                    recon_gain_is_present: false,
                    substream_count: 3,
                    coupled_substream_count: 1,
                    output_gain_flags: 0,
                    output_gain_db: 0.0,
                },
            ],
        };
        let target_51 = get_speaker_config("5.1").unwrap();
        let mut renderer_51 = ChannelRenderer::new(&mono_config, target_51).unwrap();
        renderer_51.set_default_demixing(0, None).unwrap();

        let mono_substreams = vec![
            vec![mono_raw], // Layer 0: M
            vec![l2_att],   // Layer 1: L2
            vec![l5, r5],   // Layer 2: L5/R5
            vec![c],        // Layer 2: C
            vec![lfe],      // Layer 2: LFE
        ];
        // SotF 5.1 order: FL=0, FR=1, C=2, LFE=3, SL=4, SR=5
        let mut out_51 = vec![0.0_f32; 6];
        renderer_51.render(&mono_substreams, &mut out_51, 1).unwrap();
        assert!(
            (out_51[4] - sl5).abs() < 1e-4,
            "SL5: expected {sl5}, got {}",
            out_51[4]
        );
        assert!(
            (out_51[5] - sr5).abs() < 1e-4,
            "SR5: expected {sr5}, got {}",
            out_51[5]
        );
    }
}

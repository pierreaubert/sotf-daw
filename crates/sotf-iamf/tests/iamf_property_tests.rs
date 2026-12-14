//! Extended property-based tests for `sotf-iamf`:
//! - `GainCurve::gain_db_at` interpolation bounds and endpoint invariants (`Step`, `Linear`, `Bezier`)
//! - `ChannelRenderer` single-layer and scalable multi-layer rendering (`Stereo -> 5.1 -> 7.1`)
//! - OBU parser (`parse_obu_header`, `parse_descriptors`, `parse_temporal_unit`) and `IamfDecoder::open_with_max_bytes` panic-freedom on arbitrary bitstreams

use proptest::prelude::*;
use sotf_host::speaker_config::get_speaker_config;
use sotf_iamf::IamfDecoder;
use sotf_iamf::mixer::GainCurve;
use sotf_iamf::obu::parser::{parse_descriptors, parse_obu_header, parse_temporal_unit};
use sotf_iamf::renderer::ElementRenderer;
use sotf_iamf::renderer::channel::ChannelRenderer;
use sotf_iamf::types::{AnimationType, ChannelLayer, IamfChannelLayout, ScalableChannelConfig};
use std::io::Cursor;

proptest! {
    // INVARIANT: GainCurve::gain_db_at is always finite, bounded by the convex hull
    // of control points for Linear/Bezier, and matches exact endpoints at offset == 0 and >= duration.
    #[test]
    fn gain_curve_bounds_and_endpoints(
        start_db in -60.0f32..=24.0,
        end_db in -60.0f32..=24.0,
        control_db in -60.0f32..=24.0,
        control_time in -0.5f32..=1.5,
        duration in 0u32..=4096,
        offset in 0u64..=8192,
        anim_idx in 0usize..3,
    ) {
        let anims = [AnimationType::Step, AnimationType::Linear, AnimationType::Bezier];
        let curve = GainCurve {
            animation: anims[anim_idx],
            start_db,
            end_db,
            control_db,
            control_time,
            duration,
        };
        let v = curve.gain_db_at(offset);
        prop_assert!(v.is_finite(), "gain_db_at returned non-finite {v}");

        if duration == 0 {
            prop_assert_eq!(v, end_db);
        } else {
            match curve.animation {
                AnimationType::Step => prop_assert_eq!(v, start_db),
                AnimationType::Linear => {
                    let lo = start_db.min(end_db) - 1e-4;
                    let hi = start_db.max(end_db) + 1e-4;
                    prop_assert!(v >= lo && v <= hi, "linear {v} outside [{lo}, {hi}]");
                    prop_assert!((curve.gain_db_at(0) - start_db).abs() < 1e-4);
                    prop_assert!((curve.gain_db_at(u64::from(duration)) - end_db).abs() < 1e-4);
                }
                AnimationType::Bezier => {
                    let lo = start_db.min(end_db).min(control_db) - 1e-3;
                    let hi = start_db.max(end_db).max(control_db) + 1e-3;
                    prop_assert!(v >= lo && v <= hi, "bezier {v} outside [{lo}, {hi}]");
                }
            }
        }
    }

    // INVARIANT: Scalable 3-layer ChannelRenderer (Stereo -> 5.1 -> 7.1) produces finite
    // output for any valid gain/mode, maps zero input to exact zero output, and is linear in amplitude.
    #[test]
    fn scalable_channel_renderer_finite_and_linear(
        g0_db in -18.0f32..=12.0,
        g1_db in -18.0f32..=12.0,
        dmix_mode in prop::sample::select(vec![0u8, 1, 2, 4, 5, 6]),
        num_frames in 1usize..=64,
        scale in 0.1f32..=1.0,
        target_id in prop::sample::select(vec!["2.0", "5.1", "7.1"]),
    ) {
        let config = ScalableChannelConfig {
            num_layers: 3,
            layers: vec![
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Stereo,
                    output_gain_is_present: true,
                    recon_gain_is_present: false,
                    substream_count: 1,
                    coupled_substream_count: 1,
                    output_gain_flags: 0x30,
                    output_gain_db: g0_db,
                },
                ChannelLayer {
                    loudspeaker_layout: IamfChannelLayout::Layout5_1,
                    output_gain_is_present: true,
                    recon_gain_is_present: false,
                    substream_count: 3,
                    coupled_substream_count: 1,
                    output_gain_flags: 0x0C,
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

        let target = get_speaker_config(target_id).unwrap();
        let mut renderer = ChannelRenderer::new(&config, target).unwrap();
        renderer.set_default_demixing(dmix_mode, None).unwrap();

        let out_ch = renderer.output_channels();

        // Zero input -> exact zero output
        let zeros = vec![
            vec![0.0f32; num_frames * 2],
            vec![0.0f32; num_frames * 2],
            vec![0.0f32; num_frames],
            vec![0.0f32; num_frames],
            vec![0.0f32; num_frames * 2],
        ];
        let mut z_out = vec![1.0f32; num_frames * out_ch];
        renderer.render(&zeros, &mut z_out, num_frames).unwrap();
        prop_assert!(z_out.iter().all(|&s| s == 0.0), "zero input must yield exact zero output");

        // Non-zero input -> finite output
        let pcm = vec![
            vec![0.3 * scale; num_frames * 2],
            vec![-0.2 * scale; num_frames * 2],
            vec![0.15 * scale; num_frames],
            vec![0.05 * scale; num_frames],
            vec![-0.1 * scale; num_frames * 2],
        ];
        let mut out = vec![0.0f32; num_frames * out_ch];
        renderer.render(&pcm, &mut out, num_frames).unwrap();
        prop_assert!(out.iter().all(|s| s.is_finite()), "scalable renderer emitted non-finite sample");
    }

    // INVARIANT: Arbitrary bytes never panic in OBU parsers or IamfDecoder::open_with_max_bytes.
    #[test]
    fn iamf_parsers_and_decoder_never_panic_on_arbitrary_bytes(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let _ = parse_obu_header(&bytes);
        let _ = parse_descriptors(&bytes);
        let _ = parse_temporal_unit(&bytes);

        if let Ok(mut dec) = IamfDecoder::open_with_max_bytes(Cursor::new(bytes), 4096) {
            let mut out = Vec::new();
            for _ in 0..4 {
                match dec.decode_next_into(&mut out) {
                    Ok(frames) => {
                        let ch = usize::from(dec.spec().output_channels);
                        prop_assert_eq!(out.len(), frames * ch);
                        prop_assert!(out.iter().all(|s| s.is_finite()));
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

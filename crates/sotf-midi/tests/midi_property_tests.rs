//! Extended property-based tests for `sotf-midi`:
//! - UMP decoding on arbitrary 32-bit word streams & encode/decode round-trips
//! - Universal `SysEx` (`IdentityReply`, `GmMode`, `MasterControl`) & arbitrary byte decoding
//! - HUI and Mackie Control surface encode/decode & stream state machines
//! - Sequencer `MidiClip::iter_events_in_range` equivalence & `MidiRegion::overlaps`
//! - Value scaling (`midi_to_param`, `param_to_midi`, `apply_relative_delta`, `scaling_for_param`)
//! - MIDI clock scheduling invariants

use proptest::prelude::*;
use sotf_audio_player_midi::auto_map::scaling_for_param;
use sotf_audio_player_midi::mapping::{
    ValueScaling, apply_relative_delta, midi_to_param, param_to_midi,
};
use sotf_audio_player_midi::message::sysex::{
    decode_gm_system, decode_identity_reply, decode_identity_request, decode_master_control,
    encode_gm_system, encode_identity_reply, encode_identity_request, encode_master_control,
};
use sotf_audio_player_midi::surfaces::{hui, mackie};
use sotf_audio_player_midi::{
    GmMode, HuiFaderStream, HuiMeterSide, IdentityReply, MackieMeterLevel, MackieRingMode,
    ManufacturerId, MasterControl, Midi2Voice, MidiClip, MidiEvent, MidiMessage, MidiRegion,
    NoteAttribute, SysexStatus, UmpMessage, UmpUtility, clock_tick_interval_samples,
    schedule_clock_ticks_for_block,
};
use sotf_host::param_specs::ParamSpec;

proptest! {
    // INVARIANT: Arbitrary UMP 32-bit word slices never panic in UmpMessage::decode,
    // and any Some((msg, used)) consumes 1..=words.len() words and re-encodes cleanly.
    #[test]
    fn ump_decode_never_panics_on_arbitrary_words(words in prop::collection::vec(any::<u32>(), 0..16)) {
        if let Some((msg, used)) = UmpMessage::decode(&words) {
            prop_assert!(used >= 1 && used <= words.len(), "invalid used word count {used}");
            let reencoded = msg.encode();
            prop_assert!(reencoded.is_ok(), "decoded UMP failed re-encode: {msg:?} -> {reencoded:?}");
        }
    }

    // INVARIANT: UMP MIDI 1.0 NoteOn (including velocity 0 across all 16 channels) round-trips identically.
    #[test]
    fn ump_midi1_note_on_roundtrip_all_channels(
        group in 0u8..16,
        channel in 0u8..16,
        note in 0u8..128,
        velocity in 0u8..128,
    ) {
        let msg = UmpMessage::Midi1Voice {
            group,
            message: Box::new(MidiMessage::NoteOn { channel, note, velocity }),
        };
        let words = msg.encode().unwrap();
        let (decoded, used) = UmpMessage::decode(&words).unwrap();
        prop_assert_eq!(used, words.len());
        prop_assert_eq!(decoded, msg);
    }

    // INVARIANT: UMP MIDI 2.0 NoteOn and Utility messages round-trip losslessly.
    #[test]
    fn ump_midi2_and_utility_roundtrip(
        group in 0u8..16,
        channel in 0u8..16,
        note in 0u8..128,
        velocity in any::<u16>(),
        pitch79 in any::<u16>(),
        ts in any::<u16>(),
    ) {
        let voice = UmpMessage::Midi2Voice {
            group,
            message: Midi2Voice::NoteOn {
                channel,
                note,
                velocity,
                attribute: NoteAttribute::Pitch79(pitch79),
            },
        };
        let words = voice.encode().unwrap();
        let (decoded, used) = UmpMessage::decode(&words).unwrap();
        prop_assert_eq!(used, words.len());
        prop_assert_eq!(decoded, voice);

        let util = UmpMessage::Utility {
            group: 0,
            op: UmpUtility::JrTimestamp(ts),
        };
        let uwords = util.encode().unwrap();
        let (udecoded, uused) = UmpMessage::decode(&uwords).unwrap();
        prop_assert_eq!(uused, uwords.len());
        prop_assert_eq!(udecoded, util);
    }

    // INVARIANT: UMP Sysex7 / Sysex8 round-trip for valid payload sizes.
    #[test]
    fn ump_sysex7_and_sysex8_roundtrip(
        group in 0u8..16,
        stream_id in any::<u8>(),
        bytes7 in prop::collection::vec(0u8..128, 0..=6),
        bytes8 in prop::collection::vec(any::<u8>(), 0..=13),
    ) {
        let s7 = UmpMessage::Sysex7 {
            group,
            status: SysexStatus::Complete,
            bytes: bytes7,
        };
        let w7 = s7.encode().unwrap();
        let (d7, u7) = UmpMessage::decode(&w7).unwrap();
        prop_assert_eq!(u7, w7.len());
        prop_assert_eq!(d7, s7);

        let s8 = UmpMessage::Sysex8 {
            group,
            stream_id,
            status: SysexStatus::Complete,
            bytes: bytes8,
        };
        let w8 = s8.encode().unwrap();
        let (d8, u8_used) = UmpMessage::decode(&w8).unwrap();
        prop_assert_eq!(u8_used, w8.len());
        prop_assert_eq!(d8, s8);
    }

    // INVARIANT: SysEx Identity Request/Reply, GM System, and MasterControl emit 7-bit-clean
    // payloads and round-trip losslessly.
    #[test]
    fn sysex_universal_roundtrips_are_7bit_safe(
        device in 0u8..128,
        mfr_short in 1u8..128,
        family in 0u16..=0x3FFF,
        model in 0u16..=0x3FFF,
        v0 in 0u8..128,
        v1 in 0u8..128,
        v2 in 0u8..128,
        v3 in 0u8..128,
        mc_val in 0u16..=0x3FFF,
        gm_idx in 0usize..3,
    ) {
        let req = encode_identity_request(device);
        prop_assert!(req[1..req.len() - 1].iter().all(|&b| b < 0x80));
        prop_assert_eq!(decode_identity_request(&req), Some(device));

        let reply = IdentityReply {
            manufacturer: ManufacturerId::One(mfr_short),
            family,
            model,
            version: [v0, v1, v2, v3],
        };
        let encoded_reply = encode_identity_reply(device, &reply);
        prop_assert!(encoded_reply[1..encoded_reply.len() - 1].iter().all(|&b| b < 0x80));
        prop_assert_eq!(decode_identity_reply(&encoded_reply), Some((device, reply)));

        let gm_modes = [GmMode::Gm1On, GmMode::GmOff, GmMode::Gm2On];
        let gm = gm_modes[gm_idx];
        let enc_gm = encode_gm_system(device, gm);
        prop_assert_eq!(decode_gm_system(&enc_gm), Some((device, gm)));

        let mc = MasterControl::Volume(mc_val);
        let enc_mc = encode_master_control(device, mc).unwrap();
        prop_assert!(enc_mc[1..enc_mc.len() - 1].iter().all(|&b| b < 0x80));
        prop_assert_eq!(decode_master_control(&enc_mc), Some((device, mc)));
    }

    // INVARIANT: Consecutive HUI 14-bit fader moves never emit torn values across pairs.
    #[test]
    fn hui_fader_stream_consecutive_moves_exact(
        zone in 0u8..8,
        values in prop::collection::vec(0u16..=0x3FFF, 1..20),
        msb_first in any::<bool>(),
    ) {
        let mut stream = HuiFaderStream::new();
        for v in values {
            let [hi, lo] = hui::fader_position(zone, v).unwrap();
            let (first, second) = if msb_first { (&hi, &lo) } else { (&lo, &hi) };
            prop_assert_eq!(stream.push(first), None, "first half must never emit a torn value");
            prop_assert_eq!(stream.push(second), Some((zone, v)));
        }
    }

    // INVARIANT: HUI meter & Mackie fader/ring/meter round-trip losslessly.
    #[test]
    fn surface_encoders_roundtrip(
        strip in 0u8..8,
        fader in 0u16..=0x3FFF,
        hui_level in 0u8..=12,
        is_right in any::<bool>(),
        ring_val in 0u8..=11,
        ring_led in any::<bool>(),
        mackie_level in 0u8..=12,
    ) {
        let side = if is_right { HuiMeterSide::Right } else { HuiMeterSide::Left };
        let hm = hui::meter(strip, side, hui_level).unwrap();
        prop_assert_eq!(hui::decode_meter(&hm), Some((strip, side, hui_level)));

        let mf = mackie::fader_position(strip, fader).unwrap();
        prop_assert_eq!(mackie::decode_fader(&mf), Some((strip, fader)));

        let mr = mackie::vpot_ring(strip, MackieRingMode::SingleDot, ring_val, ring_led).unwrap();
        prop_assert_eq!(
            mackie::decode_ring(&mr),
            Some((strip, MackieRingMode::SingleDot, ring_val, ring_led))
        );

        let ml = MackieMeterLevel::from_nibble(mackie_level).unwrap();
        let mm = mackie::meter(strip, ml).unwrap();
        prop_assert_eq!(mackie::decode_meter(&mm), Some((strip, ml)));
    }

    // INVARIANT: MidiClip::iter_events_in_range agrees identically with a linear scan.
    #[test]
    fn midi_clip_range_query_matches_linear_scan(
        times in prop::collection::vec(0u64..=10_000, 0..40),
        start in 0u64..=10_000,
        len in 0u64..=5_000,
    ) {
        let mut clip = MidiClip::new(10_000);
        for (i, t) in times.iter().enumerate() {
            clip.add_event(MidiEvent::note_on(*t, 0, (i % 127) as u8, 100));
        }
        clip.sort();

        let end = start.saturating_add(len);
        let expected: Vec<&MidiEvent> = clip
            .events
            .iter()
            .filter(|e| e.time_samples >= start && e.time_samples < end)
            .collect();
        let actual: Vec<&MidiEvent> = clip.iter_events_in_range(start, len).collect();
        prop_assert_eq!(actual, expected);

        let region = MidiRegion::new(clip, 500);
        let reg_end = region.end_samples();
        prop_assert_eq!(
            region.overlaps(start, len),
            500 < end && reg_end > start
        );
    }

    // INVARIANT: ValueScaling midi_to_param is bounded and monotonic; param_to_midi stays in 0..=127.
    #[test]
    fn value_scaling_monotonic_and_bounded(
        min in -100.0f64..100.0,
        span in 0.5f64..200.0,
        a in 0u8..=127,
        b in 0u8..=127,
        delta in -20.0f64..=20.0,
    ) {
        let max = min + span;
        let lo = a.min(b);
        let hi = a.max(b);
        for scaling in [
            ValueScaling::Linear,
            ValueScaling::Toggle,
            ValueScaling::Stepped(5),
        ] {
            let v_lo = midi_to_param(lo, min, max, scaling);
            let v_hi = midi_to_param(hi, min, max, scaling);
            prop_assert!(v_lo.is_finite() && v_hi.is_finite());
            prop_assert!(v_lo >= min - 1e-9 && v_lo <= max + 1e-9);
            prop_assert!(v_hi >= min - 1e-9 && v_hi <= max + 1e-9);
            prop_assert!(v_lo <= v_hi + 1e-9);
            prop_assert!(param_to_midi(v_lo, min, max, scaling) <= 127);
        }

        // Logarithmic requires min > 0
        let pos_min = min.abs() + 1.0;
        let pos_max = pos_min + span;
        let lv_lo = midi_to_param(lo, pos_min, pos_max, ValueScaling::Logarithmic);
        let lv_hi = midi_to_param(hi, pos_min, pos_max, ValueScaling::Logarithmic);
        prop_assert!(lv_lo >= pos_min - 1e-6 && lv_hi <= pos_max + 1e-6);
        prop_assert!(lv_lo <= lv_hi + 1e-6);

        let moved = apply_relative_delta(min + span * 0.5, delta, min, max, 0.1);
        prop_assert!(moved >= min && moved <= max);
    }

    // INVARIANT: Wide integer parameter spans (> 16) always map to Linear, never Stepped via mod-256 truncation.
    #[test]
    fn scaling_for_param_wide_int_never_wraps(
        min in -1000i64..=1000,
        span in 17i64..=5000,
    ) {
        let spec = ParamSpec::int("Wide", "wide", min, min, min + span, 1, "", "General");
        prop_assert_eq!(scaling_for_param(&spec), ValueScaling::Linear);
    }

    // INVARIANT: MIDI clock tick scheduling emits strictly increasing in-block sample offsets.
    #[test]
    fn midi_clock_tick_scheduling_invariants(
        bpm in 30.0f64..=240.0,
        sr in prop::sample::select(vec![44_100u32, 48_000, 96_000]),
        start in 0u64..=100_000,
        block_frames in 1usize..=2048,
    ) {
        let interval = clock_tick_interval_samples(bpm, sr, 24).unwrap();
        prop_assert!(interval.is_finite() && interval > 0.0);
        let ticks = schedule_clock_ticks_for_block(bpm, sr, 24, start, block_frames);
        for w in ticks.windows(2) {
            prop_assert!(w[0] <= w[1], "tick offsets not monotonic: {:?}", ticks);
        }
        for &offset in &ticks {
            prop_assert!(offset < block_frames, "tick offset {offset} >= block_frames {block_frames}");
        }
    }
}

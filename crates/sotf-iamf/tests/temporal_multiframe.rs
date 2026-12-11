//! Three complete FFmpeg-generated delimiter-free stereo PCM and FLAC units.
use sotf_iamf::{IamfDecoder, error::IamfError};
use std::io::Cursor;

#[test]
fn ffmpeg_multiframe_streams_match_their_lossless_tones() {
    for (name, data, tolerance) in [
        (
            "pcm_s16le",
            &include_bytes!("data/ffmpeg_multiframe_pcm.iamf")[..],
            2.0e-5_f64,
        ),
        (
            "flac",
            &include_bytes!("data/ffmpeg_multiframe_flac.iamf")[..],
            2.0e-6_f64,
        ),
    ] {
        let mut decoder = IamfDecoder::open(Cursor::new(data)).expect("open FFmpeg IAMF");
        let mut output = Vec::new();
        let mut samples = Vec::new();
        loop {
            match decoder.decode_next_into(&mut output) {
                Ok(frames) => {
                    samples.extend_from_slice(&output);
                    assert!(frames > 0, "{name}: empty temporal unit");
                }
                Err(IamfError::EndOfStream) => break,
                Err(error) => panic!("{name}: decode failed: {error}"),
            }
        }
        assert_eq!(samples.len(), 3_072 * 2, "{name}: full stream");
        for (frame, stereo) in samples.as_chunks::<2>().0.iter().enumerate() {
            for (channel, amplitude, frequency) in [(0, 0.25, 220.0), (1, 0.125, 347.0)] {
                let expected =
                    amplitude * (std::f64::consts::TAU * frequency * frame as f64 / 48_000.0).sin();
                assert!(
                    (f64::from(stereo[channel]) - expected).abs() <= tolerance,
                    "{name}: frame={frame} channel={channel} got={} expected={expected}",
                    stereo[channel]
                );
            }
        }
    }
}

fn encode_leb(mut value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        bytes.push(byte);
        if value == 0 {
            return bytes;
        }
    }
}

fn with_trimmed_endpoints(original: &[u8]) -> Vec<u8> {
    use sotf_iamf::obu::parser::read_leb128;
    let mut frames = Vec::new();
    let mut cursor = 0;
    while cursor < original.len() {
        let (size, size_len) = read_leb128(&original[cursor + 1..]).unwrap();
        let payload = cursor + 1 + size_len;
        let end = payload + size as usize;
        if original[cursor] >> 3 == 6 {
            frames.push((cursor, payload, end));
        }
        cursor = end;
    }
    assert!(frames.len() > 2);
    let mut result = Vec::new();
    let mut copied = 0;
    for (index, &(start, payload, end)) in frames.iter().enumerate() {
        if index != 0 && index + 1 != frames.len() {
            continue;
        }
        result.extend_from_slice(&original[copied..start]);
        if index == 0 {
            result.push(original[start] | 3);
            result.extend(encode_leb(end - payload + 5));
            result.extend_from_slice(&[0, 13, 2, 0xaa, 0x55]);
        } else {
            result.push(original[start] | 2);
            result.extend(encode_leb(end - payload + 2));
            result.extend_from_slice(&[9, 0]);
        }
        result.extend_from_slice(&original[payload..end]);
        copied = end;
    }
    result.extend_from_slice(&original[copied..]);
    result
}

#[test]
fn standards_sized_trim_and_extension_preserve_lossless_pcm() {
    let encoded = with_trimmed_endpoints(include_bytes!("data/ffmpeg_multiframe_pcm.iamf"));
    let mut decoder = IamfDecoder::open(Cursor::new(encoded)).unwrap();
    let mut block = Vec::new();
    let mut samples = Vec::new();
    loop {
        match decoder.decode_next_into(&mut block) {
            Ok(_) => samples.extend_from_slice(&block),
            Err(IamfError::EndOfStream) => break,
            Err(error) => panic!("trimmed stream decode: {error}"),
        }
    }
    assert_eq!(samples.len(), (3_072 - 13 - 9) * 2);
    for (frame, stereo) in samples.as_chunks::<2>().0.iter().enumerate() {
        for (channel, amplitude, frequency) in [(0, 0.25, 220.0), (1, 0.125, 347.0)] {
            let expected = amplitude
                * (std::f64::consts::TAU * frequency * (frame + 13) as f64 / 48_000.0).sin();
            assert!(
                (f64::from(stereo[channel]) - expected).abs() <= 2.0e-5,
                "trimmed frame={frame} channel={channel} got={} expected={expected}",
                stereo[channel]
            );
        }
    }
}

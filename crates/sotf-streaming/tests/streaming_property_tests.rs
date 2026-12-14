//! Extended property-based tests for `sotf-streaming`:
//! - `MpdStreamUrl::parse` round-trips, control-char rejection, and arbitrary-string safety
//! - `parse_content_range` RFC 9110 invariants and malformed-header resilience
//! - `PcmStreamFormat` and `PcmStreamChunk` invariants
//! - `IcyMetadata::parse` extended edge cases (embedded NULs, invalid UTF-8, stray quotes)
//! - HLS media playlist parsing, implicit byte ranges, and SSRF protection (`--features hls`)

use proptest::prelude::*;
use sotf_streaming::fuzz_support::parse_content_range_str;
use sotf_streaming::mpd_source::MpdStreamUrl;
use sotf_streaming::{IcyMetadata, PcmStreamChunk, PcmStreamFormat};

proptest! {
    // INVARIANT: Valid mpd-stream:// URLs round-trip host, ports, path, and optional password.
    #[test]
    fn mpd_stream_url_roundtrip(
        host in "[a-z0-9.-]{1,24}",
        control_port in 1u16..=65535,
        httpd_port in 1u16..=65535,
        path in "[a-zA-Z0-9_./-]{1,40}",
        password in prop::option::of("[a-zA-Z0-9_-]{1,20}"),
    ) {
        let url = match &password {
            Some(pw) => format!("mpd-stream://{host}:{control_port}:{httpd_port}/{path}?password={pw}"),
            None => format!("mpd-stream://{host}:{control_port}:{httpd_port}/{path}"),
        };
        let parsed = MpdStreamUrl::parse(&url).unwrap();
        prop_assert_eq!(parsed.host, host);
        prop_assert_eq!(parsed.control_port, control_port);
        prop_assert_eq!(parsed.httpd_port, httpd_port);
        prop_assert_eq!(parsed.file_path, path);
        prop_assert_eq!(parsed.password, password);
    }

    // INVARIANT: MpdStreamUrl::parse rejects CRLF / NUL / control-char injection in path and password.
    #[test]
    fn mpd_stream_url_rejects_control_char_injection(
        prefix in "[a-zA-Z0-9_-]{0,8}",
        suffix in "[a-zA-Z0-9_-]{0,8}",
        ctrl in prop::sample::select(vec!['\r', '\n', '\0']),
        in_password in any::<bool>(),
    ) {
        let url = if in_password {
            format!("mpd-stream://127.0.0.1:6600:8000/track.flac?password={prefix}{ctrl}{suffix}")
        } else {
            format!("mpd-stream://127.0.0.1:6600:8000/{prefix}{ctrl}{suffix}.flac")
        };
        prop_assert!(
            MpdStreamUrl::parse(&url).is_err(),
            "control char injection must be rejected: {:?}",
            url
        );
    }

    // INVARIANT: MpdStreamUrl::parse never panics on arbitrary Unicode strings.
    #[test]
    fn mpd_stream_url_arbitrary_input_never_panics(s in ".*") {
        let _ = MpdStreamUrl::parse(&s);
    }

    // INVARIANT: Valid HTTP Content-Range headers parse back exact (start, end, total),
    // and inverted ranges (end < start) or total <= end are always rejected.
    #[test]
    fn content_range_roundtrip_and_bounds(
        start in 0u64..=10_000_000,
        span in 0u64..=10_000_000,
        extra in 1u64..=10_000_000,
        known_total in any::<bool>(),
    ) {
        let end = start + span;
        let header = if known_total {
            let total = end + extra;
            format!("bytes {start}-{end}/{total}")
        } else {
            format!("bytes {start}-{end}/*")
        };
        let (s, e, t) = parse_content_range_str(&header).unwrap();
        prop_assert_eq!(s, start);
        prop_assert_eq!(e, end);
        prop_assert_eq!(t, if known_total { Some(end + extra) } else { None });

        // total <= end must be rejected
        let bad_total = format!("bytes {start}-{end}/{end}");
        prop_assert!(parse_content_range_str(&bad_total).is_err());

        // end < start must be rejected when start > 0
        if start > 0 {
            let bad_span = format!("bytes {start}-{}/*", start - 1);
            prop_assert!(parse_content_range_str(&bad_span).is_err());
        }
    }

    // INVARIANT: Arbitrary strings never panic in Content-Range parsing.
    #[test]
    fn content_range_arbitrary_string_never_panics(s in ".*") {
        let _ = parse_content_range_str(&s);
    }

    // INVARIANT: IcyMetadata::parse handles arbitrary raw bytes including 0xFF and NULs without panicking.
    #[test]
    fn icy_parse_arbitrary_bytes_full_range_no_panic(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        let meta = IcyMetadata::parse(&bytes);
        if let Some(title) = meta.stream_title {
            prop_assert!(!title.is_empty());
        }
        if let Some(url) = meta.stream_url {
            prop_assert!(!url.is_empty());
        }
    }

    // INVARIANT: PcmStreamFormat & PcmStreamChunk preserve format and reject mismatched lengths.
    #[test]
    fn pcm_stream_chunk_preserves_format(
        sr in prop::sample::select(vec![44_100u32, 48_000, 96_000, 192_000]),
        ch in 1u16..=8,
        frames in 0usize..=256,
    ) {
        let fmt = PcmStreamFormat::new(sr, ch);
        let samples = vec![0.25f32; frames * usize::from(ch)];
        let chunk = PcmStreamChunk::new(samples.clone(), frames, ch, sr).unwrap();
        prop_assert_eq!(chunk.format, fmt);
        prop_assert_eq!(chunk.num_frames, frames);
        prop_assert_eq!(chunk.samples.len(), samples.len());

        // Mismatched sample count must fail cleanly.
        let mut bad = samples;
        bad.push(0.0);
        prop_assert!(PcmStreamChunk::new(bad, frames, ch, sr).is_err());
    }
}

#[cfg(feature = "hls")]
proptest! {
    // INVARIANT: HLS parser accepts valid media playlists with arbitrary segment counts
    // and optional implicit-offset #EXT-X-MAP byte ranges (RFC 8216 §4.3.2.5).
    #[test]
    fn hls_media_playlist_valid_segments_and_map(
        n_segs in 1usize..=24,
        map_len in 16u64..=8192,
        include_map in any::<bool>(),
    ) {
        use std::fmt::Write as _;

        let mut pl = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n");
        if include_map {
            let _ = writeln!(pl, "#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"{map_len}\"");
        }
        for i in 0..n_segs {
            let _ = writeln!(pl, "#EXTINF:4.0,\nseg_{i}.m4s");
        }
        pl.push_str("#EXT-X-ENDLIST\n");

        let count = sotf_streaming::fuzz_support::parse_hls_playlist_str(
            "https://example.com/audio/stream.m3u8",
            &pl,
        )
        .unwrap();
        let expected = n_segs + usize::from(include_map);
        prop_assert_eq!(count, expected);
    }

    // INVARIANT: HLS parser rejects SSRF private/loopback targets when base URL is public.
    #[test]
    fn hls_rejects_private_ssrf_targets(
        host in prop::sample::select(vec![
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "localhost",
            "[::1]",
        ]),
    ) {
        let pl = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:4.0,\nhttps://{host}/secret.ts\n#EXT-X-ENDLIST\n"
        );
        let res = sotf_streaming::fuzz_support::parse_hls_playlist_str(
            "https://example.com/live/index.m3u8",
            &pl,
        );
        prop_assert!(res.is_err(), "SSRF target {host} must be rejected");
    }

    // INVARIANT: Arbitrary text never panics in HLS playlist parsing.
    #[test]
    fn hls_arbitrary_playlist_never_panics(s in ".*") {
        let _ = sotf_streaming::fuzz_support::parse_hls_playlist_str(
            "https://example.com/audio/stream.m3u8",
            &s,
        );
    }
}

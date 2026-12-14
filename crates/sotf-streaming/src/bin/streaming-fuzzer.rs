//! Deterministic multi-target fuzzer for `sotf-streaming`.
//!
//! Targets:
//! - `icy`: `IcyMetadata::parse` on mutated ICY headers and arbitrary raw byte buffers
//! - `mpd`: `MpdStreamUrl::parse` on mutated URLs, percent-encoding, and control-char injections
//! - `range`: HTTP `Content-Range` parser on mutated headers and arbitrary strings
//! - `hls`: HLS media playlist parser (when compiled with `--features hls`)

use sotf_streaming::IcyMetadata;
use sotf_streaming::fuzz_support::parse_content_range_str;
use sotf_streaming::mpd_source::MpdStreamUrl;
use std::panic::{AssertUnwindSafe, catch_unwind};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }
    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }
    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = self.next_u8();
        }
    }
}

fn mutate_ascii(s: &str, rng: &mut Rng) -> String {
    let mut bytes = s.as_bytes().to_vec();
    let n = 1 + rng.range(5);
    for _ in 0..n {
        match rng.range(4) {
            0 if !bytes.is_empty() => {
                let i = rng.range(bytes.len());
                bytes[i] = rng.next_u8();
            }
            1 if !bytes.is_empty() => {
                let i = rng.range(bytes.len());
                bytes.remove(i);
            }
            2 => {
                let i = rng.range(bytes.len() + 1);
                bytes.insert(i, rng.next_u8());
            }
            _ => {
                let new_len = rng.range(bytes.len() + 1);
                bytes.truncate(new_len);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn guard<F: FnOnce() -> Result<(), String>>(
    target: &str,
    seed: u64,
    case: usize,
    f: F,
) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("target={target} seed={seed} case={case}: {e}")),
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic>".into());
            Err(format!("target={target} seed={seed} case={case}: PANIC: {msg}"))
        }
    }
}

fn main() {
    let mut seed = 1u64;
    let mut cases = 2_000usize;
    let mut verbose = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                seed = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--cases" => {
                i += 1;
                cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(2_000);
            }
            "--verbose" => verbose = true,
            "-h" | "--help" => {
                eprintln!("usage: streaming-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]");
                return;
            }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    match run_all(seed, cases, verbose) {
        Ok(ops) => println!("streaming-fuzzer ok: seed={seed}, cases={cases}, total_ops={ops}"),
        Err(err) => {
            eprintln!("streaming-fuzzer FAILED: {err}");
            std::process::exit(1);
        }
    }
}

fn run_all(seed: u64, cases: usize, verbose: bool) -> Result<usize, String> {
    let mut total = 0;
    total += fuzz_icy(seed.wrapping_add(1), cases)?;
    if verbose {
        eprintln!("[streaming-fuzzer] icy ok ({cases} cases)");
    }
    total += fuzz_mpd(seed.wrapping_add(2), cases)?;
    if verbose {
        eprintln!("[streaming-fuzzer] mpd ok ({cases} cases)");
    }
    total += fuzz_content_range(seed.wrapping_add(3), cases)?;
    if verbose {
        eprintln!("[streaming-fuzzer] content_range ok ({cases} cases)");
    }
    #[cfg(feature = "hls")]
    {
        total += fuzz_hls(seed.wrapping_add(4), cases)?;
        if verbose {
            eprintln!("[streaming-fuzzer] hls ok ({cases} cases)");
        }
    }
    Ok(total)
}

fn fuzz_icy(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base = b"StreamTitle='Artist - Song';StreamUrl='https://example.com';\0\0";
    for case in 0..cases {
        let mut buf = if case % 2 == 0 {
            let mut b = base.to_vec();
            let flips = 1 + rng.range(6);
            for _ in 0..flips {
                let idx = rng.range(b.len());
                b[idx] = rng.next_u8();
            }
            b
        } else {
            let len = rng.range(256);
            let mut b = vec![0u8; len];
            rng.fill_bytes(&mut b);
            b
        };
        if rng.range(4) == 0 && !buf.is_empty() {
            let n = rng.range(buf.len());
            buf.truncate(n);
        }
        guard("icy", seed, case, || {
            let _ = IcyMetadata::parse(&buf);
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_mpd(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base = "mpd-stream://127.0.0.1:6600:8000/music/album%20track.flac?password=sec%21ret";
    for case in 0..cases {
        let input = mutate_ascii(base, &mut rng);
        guard("mpd", seed, case, || {
            let _ = MpdStreamUrl::parse(&input);
            Ok(())
        })?;
    }
    Ok(cases)
}

fn fuzz_content_range(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base = "bytes 0-1023/2048";
    for case in 0..cases {
        let input = mutate_ascii(base, &mut rng);
        guard("content_range", seed, case, || {
            if let Ok((s, e, t)) = parse_content_range_str(&input) {
                if e < s {
                    return Err(format!("parsed inverted range {s}-{e}"));
                }
                if let Some(total) = t
                    && total <= e
                {
                    return Err(format!("parsed invalid total {total} <= {e}"));
                }
            }
            Ok(())
        })?;
    }
    Ok(cases)
}

#[cfg(feature = "hls")]
fn fuzz_hls(seed: u64, cases: usize) -> Result<usize, String> {
    let mut rng = Rng::new(seed);
    let base = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720\"\n#EXTINF:4.0,\n#EXT-X-BYTERANGE:1024@720\nseg0.m4s\n#EXTINF:4.0,\nseg1.m4s\n#EXT-X-ENDLIST\n";
    for case in 0..cases {
        let input = mutate_ascii(base, &mut rng);
        guard("hls", seed, case, || {
            let _ = sotf_streaming::fuzz_support::parse_hls_playlist_str(
                "https://example.com/audio/index.m3u8",
                &input,
            );
            Ok(())
        })?;
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_fuzzer_smoke() {
        let ops = run_all(1, 200, false).expect("streaming-fuzzer smoke failed");
        assert!(ops >= 600);
    }
}

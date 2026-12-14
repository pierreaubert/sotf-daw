//! Deterministic multi-target fuzzer for `driver-hal`.
//!
//! Targets (macOS):
//! - `cipher`: ChaCha20-Poly1305 AEAD encrypt/decrypt round-trip & tamper fuzzing
//! - `ring`: `SharedAudioBuffer` plaintext & encrypted FIFO ring wrap-around fuzzing
//! - `reconfigure`: randomized `reconfigure_quiesced` & header invariant checks
//! - `corrupt_shm`: `SharedAudioBuffer::open` on mutated/arbitrary shared-memory files

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("driver-hal-fuzzer: skipped (driver-hal is macOS-only)");
}

#[cfg(target_os = "macos")]
mod macos_fuzzer {
    use driver_hal::{AudioCipher, SharedAudioBuffer};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::PathBuf;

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
        fn next_f32(&mut self) -> f32 {
            ((self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32)) * 2.0 - 1.0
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

    fn temp_shm_dir(tag: &str, seed: u64) -> Result<PathBuf, String> {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("sotf_hal_fuzz_{pid}_{tag}_{seed}"));
        std::fs::create_dir_all(&dir).map_err(|e| format!("create_dir_all: {e}"))?;
        Ok(dir)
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
                Err(format!(
                    "target={target} seed={seed} case={case}: PANIC: {msg}"
                ))
            }
        }
    }

    pub fn run_all(seed: u64, cases: usize, verbose: bool) -> Result<usize, String> {
        let mut total = 0;
        total += fuzz_cipher(seed.wrapping_add(1), cases)?;
        if verbose {
            eprintln!("[driver-hal-fuzzer] cipher ok ({cases} cases)");
        }
        total += fuzz_ring(seed.wrapping_add(2), cases.min(200))?;
        if verbose {
            eprintln!("[driver-hal-fuzzer] ring ok");
        }
        total += fuzz_reconfigure(seed.wrapping_add(3), cases.min(200))?;
        if verbose {
            eprintln!("[driver-hal-fuzzer] reconfigure ok");
        }
        total += fuzz_corrupt_shm(seed.wrapping_add(4), cases.min(250))?;
        if verbose {
            eprintln!("[driver-hal-fuzzer] corrupt_shm ok");
        }
        Ok(total)
    }

    fn fuzz_cipher(seed: u64, cases: usize) -> Result<usize, String> {
        let mut rng = Rng::new(seed);
        for case in 0..cases {
            let mut key = [0u8; 32];
            rng.fill_bytes(&mut key);
            let n = 1 + rng.range(128);
            let samples: Vec<f32> = (0..n).map(|_| rng.next_f32()).collect();
            let counter = rng.next_u64();
            let flip_idx = rng.range(n * 4 + 16);
            let flip_bit = 1u8 << rng.range(8);
            let raw_len = rng.range(128);
            let mut raw = vec![0u8; raw_len];
            rng.fill_bytes(&mut raw);
            guard("cipher", seed, case, || {
                let cipher = AudioCipher::new(&key);
                let ct = cipher.encrypt(&samples, counter);
                let pt = cipher
                    .decrypt(&ct, counter)
                    .ok_or("valid ciphertext failed decrypt")?;
                if pt.len() != samples.len()
                    || pt.iter().zip(&samples).any(|(a, b)| a.to_bits() != b.to_bits())
                {
                    return Err("decrypted samples did not match plaintext".into());
                }
                let mut tampered = ct.clone();
                let idx = flip_idx % tampered.len();
                tampered[idx] ^= flip_bit;
                if cipher.decrypt(&tampered, counter).is_some() {
                    return Err("tampered ciphertext unexpectedly decrypted".into());
                }
                let _ = cipher.decrypt(&raw, counter);
                Ok(())
            })?;
        }
        Ok(cases)
    }

    fn fuzz_ring(seed: u64, cases: usize) -> Result<usize, String> {
        let mut rng = Rng::new(seed);
        let dir = temp_shm_dir("ring", seed)?;
        let path = dir.join("ring.shm");
        let mut buf = match SharedAudioBuffer::create_or_open(&path, 48_000, 64, 2) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let _ = std::fs::remove_dir_all(&dir);
                return Ok(0);
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(format!("create shm: {e}"));
            }
        };
        let mut key = [0u8; 32];
        rng.fill_bytes(&mut key);
        let cipher = AudioCipher::new(&key);

        let res = (|| -> Result<usize, String> {
            for case in 0..cases {
                let frames = 1 + rng.range(48);
                let samples: Vec<f32> = (0..frames * 2).map(|_| rng.next_f32()).collect();
                let encrypted_mode = case % 2 == 1;
                guard("ring", seed, case, || {
                    buf.flush_audio();
                    if encrypted_mode {
                        let w = buf.write_audio_encrypted(&samples, &cipher);
                        if w != frames {
                            return Err(format!("encrypted write {w} != {frames}"));
                        }
                        let mut out = vec![0.0f32; samples.len()];
                        let r = buf.read_audio_encrypted(&mut out, &cipher);
                        if r != frames || out != samples {
                            return Err("encrypted ring FIFO mismatch".into());
                        }
                    } else {
                        let w = buf.write_audio(&samples);
                        if w != frames {
                            return Err(format!("plain write {w} != {frames}"));
                        }
                        let mut out = vec![0.0f32; samples.len()];
                        let r = buf.read_audio(&mut out);
                        if r != frames || out != samples {
                            return Err("plain ring FIFO mismatch".into());
                        }
                    }
                    Ok(())
                })?;
            }
            Ok(cases)
        })();

        drop(buf);
        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    fn fuzz_reconfigure(seed: u64, cases: usize) -> Result<usize, String> {
        let mut rng = Rng::new(seed);
        let dir = temp_shm_dir("reconf", seed)?;
        let path = dir.join("reconf.shm");
        let mut buf = match SharedAudioBuffer::create_or_open(&path, 48_000, 64, 2) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let _ = std::fs::remove_dir_all(&dir);
                return Ok(0);
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(format!("create shm: {e}"));
            }
        };
        let rates = [None, Some(0u32), Some(44_100), Some(48_000), Some(96_000)];
        let frames_opts = [None, Some(0u32), Some(32), Some(64), Some(128)];
        let ch_opts = [None, Some(0u32), Some(1), Some(2), Some(4)];

        let res = (|| -> Result<usize, String> {
            for case in 0..cases {
                let sr = rates[rng.range(rates.len())];
                let bf = frames_opts[rng.range(frames_opts.len())];
                let ch = ch_opts[rng.range(ch_opts.len())];
                guard("reconfigure", seed, case, || {
                    buf.reconfigure_quiesced(sr, bf, ch);
                    if buf.sample_rate() == 0 || buf.buffer_frames() == 0 || buf.channel_count() == 0
                    {
                        return Err("reconfigure stored zero geometry in header".into());
                    }
                    Ok(())
                })?;
            }
            SharedAudioBuffer::open(&path).map_err(|e| format!("re-open failed: {e}"))?;
            Ok(cases)
        })();

        drop(buf);
        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    fn fuzz_corrupt_shm(seed: u64, cases: usize) -> Result<usize, String> {
        let mut rng = Rng::new(seed);
        let dir = temp_shm_dir("corrupt", seed)?;
        let seed_path = dir.join("seed.shm");
        let base_bytes = match SharedAudioBuffer::create_or_open(&seed_path, 48_000, 64, 2) {
            Ok(b) => {
                drop(b);
                let data = std::fs::read(&seed_path).map_err(|e| e.to_string())?;
                let _ = std::fs::remove_file(&seed_path);
                Some(data)
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(format!("create seed shm: {e}"));
            }
        };

        for case in 0..cases {
            let path = dir.join(format!("corrupt_{case}.shm"));
            let bytes = if case % 2 == 0
                && let Some(ref seed_buf) = base_bytes
            {
                let mut b = seed_buf.clone();
                let flips = 1 + rng.range(10);
                for _ in 0..flips {
                    // Focus mutations on header bytes (first 256 bytes)
                    let idx = rng.range(b.len().min(256));
                    b[idx] ^= 1u8 << rng.range(8);
                }
                if rng.range(4) == 0 && b.len() > 8 {
                    let n = rng.range(b.len());
                    b.truncate(n);
                }
                b
            } else {
                let len = rng.range(512);
                let mut b = vec![0u8; len];
                rng.fill_bytes(&mut b);
                b
            };
            std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
            let res = guard("corrupt_shm", seed, case, || {
                let _ = SharedAudioBuffer::open(&path);
                Ok(())
            });
            let _ = std::fs::remove_file(&path);
            res?;
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(cases)
    }

    pub fn cli_main() {
        let mut seed = 1u64;
        let mut cases = 500usize;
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
                    cases = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(500);
                }
                "--verbose" => verbose = true,
                "-h" | "--help" => {
                    eprintln!("usage: driver-hal-fuzzer [--seed <u64>] [--cases <usize>] [--verbose]");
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
            Ok(ops) => println!("driver-hal-fuzzer ok: seed={seed}, total_ops={ops}"),
            Err(err) => {
                eprintln!("driver-hal-fuzzer FAILED: {err}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn main() {
    macos_fuzzer::cli_main();
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos_fuzzer;

    #[test]
    fn driver_hal_fuzzer_smoke() {
        let ops = macos_fuzzer::run_all(1, 50, false).expect("driver-hal-fuzzer smoke failed");
        assert!(ops >= 100);
    }
}

# Changelog

## [Unreleased]

### Fixed

- `NullDriver` fails loudly: `initialize` and `request_config` now return `NotAvailable` instead of reporting success.
- MIDI stub `connect_input` errors instead of dropping the callback.
- XTC/binaural FFT errors degrade to silence with no panic or logging in the realtime path.
- `plugins-nih`: `--all-features` is a compile error; panics are contained with `catch_unwind`.
- Plugin scan depth is bounded (8) and cycles are broken via visited directories.
- Validate external-plugin IPC header bounds before dereference; shared memory gets post-copy lap revalidation and non-mutating encrypted availability.
- Host graph builds on the control thread only, with parallel-stage uniqueness checked; control channels are bounded and host publication is settled.
- CPAL errors are reported off the driver thread (code slot); FTZ (flush-to-zero) is enabled on callback threads.
- Heartbeat is tied to audio frame progress (no layout change); stalled output callbacks are detected when idle and HAL shared-memory backing identity is verified.
- Crossover construction enforces the declared cutoff range on all paths.
- Security: reject UNC paths, verify the macOS container, add Linux seccomp network denial and Landlock ABI 6 scope; cap the VST3 memory stream size; block SSRF redirects, HTTPS downgrades, and unsafe HLS targets in streaming.

### Changed

- `just qa` now also runs the `qa-ffi` gate (`qa-plugins` + `qa-engine` + `qa-ffi`).
- All git dependencies are rev-pinned at lockfile commits; `math-audio` and `nih-plug` resolve from pinned git revs with sibling path patches dropped; `gpui-toolkit` is unified to rev f1a07bf as a bare git dependency plus lockfile.
- Crate versions aligned across the workspace; `rust-version = "1.99.0"` declared.
- `roomeq-model` resolves via a pinned autoeq git rev for standalone builds.
- Performance: `DescriptorServer` is polled reactively and the decoder thread uses adaptive idle backoff; `driver-common`/`driver-hal` expose `has_pending_config_request` on `AudioDriver`.

### Tests

- Fix decoder integration tests (crossbeam channels, `pub DecoderThread::new`).
- Retarget linear-phase accuracy fixtures after the Kaiser beta change, with derived tolerances; retarget legacy linear-phase FFI fixtures to the resolvable 500 Hz band.
- Upmixer `speaker_config`: fix the stale normalized expectation and add an exhaustive round-trip test.
- Fix the stale EQ param-name expectation gated by `qa-ffi`.


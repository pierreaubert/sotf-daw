# sotf-daw

DAW core workspace: audio engine, plugin family and host, MIDI integration,
IAMF support, and driver transport. `sotf` (apps, player, services) and
`sotf-systemwide` (daemon) both depend on this workspace.

## Sub-crates

- **`sotf-engine`** (`sotf_audio`) -- decode, process, playback, manager
  runtime. Optional `streaming`/`hls` features wire in the local
  `crates/sotf-streaming`; the integration is fully `cfg(feature)`-gated
  with no-op fallbacks.
- **`sotf-streaming`** -- HTTP streaming input and live PCM output for the
  engine (moved here from `../sotf`; sole consumer is `sotf-engine`).
- **`sotf-plugins`** -- facade over `sotf-host` (internal/external plugin
  host), ~40 `sotf-plugin-*` DSP crates, and the `plugins-bridge`,
  `plugins-denoiser`, `plugins-ffi`, `plugins-gpui`, `plugins-nih`,
  `plugins-spatial` layers.
- **`sotf-midi`** (`sotf_audio_player_midi`) -- MIDI device management.
- **`sotf-iamf`** (`sotf_iamf`) -- IAMF decoder (uses `sotf-host` +
  `sotf-plugin-ambisonics`).
- **`driver-common`** (`driver_common`) -- platform-agnostic `AudioDriver`
  trait and a `NullDriver` placeholder for unsupported platforms (its
  `initialize`/`request_config` error `NotAvailable`). No platform-specific
  code.
- **`driver-hal`** (`driver_hal`) -- macOS-only shared-memory bridge to the
  Swift CoreAudio HAL driver (ChaCha20-Poly1305, `/tmp/sotf-{uid}/audio.shm`).

## Dependency rules

This workspace must stay independent of `sotf` and `sotf-systemwide`:

- Dependencies: daw crates only, plus external crates.io/git
  dependencies. No `../sotf` or `../sotf-systemwide` paths, not even
  optional or dev-only ones. `sotf-streaming` and the test crates
  (`crates/sotf-testkit`, `crates/sotf-test-macros`) are local members,
  so `cargo metadata` resolves with no sibling checkout present.
- `[patch.crates-io]` mirrors the vendored `nnnoiseless` fork, the pinned
  external `coreaudio-rs` fork, and the Zed `wgpu` fork pins from `sotf`; patches are
  root-workspace configuration and must be repeated here, not inherited.
- `gpui-toolkit` git dependencies are pinned to a `rev` (not floating
  `branch = "main"`); bump deliberately in step with `sotf`'s lockfile.

## Testing

```bash
just check    # workspace check (excludes plugins-ffi, see Justfile)
just lint     # workspace clippy, warnings denied
just test     # workspace tests (excludes plugins-ffi)
just qa       # qa-plugins + qa-engine + qa-ffi gates
cargo test -p driver-common --lib
cargo test -p driver-hal --lib
just --list   # full recipe list, incl. plugins-check, qa-engine, ...
```

`plugins-ffi`'s build script shells out to a nested `cargo metadata`, which
needs registry write access unavailable in some sandboxes; check it on a
normal host when touching FFI.

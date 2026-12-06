# sotf-testkit

Shared test fixtures and helpers for the SOTF workspaces.

This crate lives in `sotf-daw` and is consumed from `sotf` via a
`../sotf-daw` path dependency.

## Overview

This crate is intended to be used only as a `dev-dependency`. It provides
deterministic audio signal generators, temporary database helpers, and
(behind optional feature flags) engine / plugin test harness helpers.

## Modules

- `audio` — Deterministic sine / sweep / impulse / silence / noise generators,
  WAV read/write, RMS/peak helpers, and `data_tests/audio` lookups (resolved
  against this crate's owning workspace; `sotf` consumers resolve their own
  workspace's `data_tests` instead).
- `db` — Temporary SQLite database and temp-file helpers.
- `engine` (requires `engine` feature) — Virtual audio device detection
  (BlackHole / SotF HAL) and `EngineConfig` builders for integration tests.
- `plugin` (requires `plugin` feature) — `SinglePluginFixture` for driving a
  single in-place plugin, plus a parameter round-trip helper.
- `mock_server` (requires `plugin` feature) — Test-server helpers used by
  plugin integration tests.

## Features

- `default = []` — Only the core `audio` and `db` helpers.
- `engine` — Enables `sotf-engine` + `cpal` virtual-device helpers.
- `plugin` — Enables `sotf-host` plugin test fixtures.

## Usage

Add to a crate's `[dev-dependencies]` with the features it needs:

```toml
[dev-dependencies]
sotf-testkit = { path = "../sotf-testkit", features = ["engine", "plugin"] }
```

## Testing

```bash
# Core helpers
cargo test -p sotf-testkit

# Include optional engine / plugin helpers
cargo test -p sotf-testkit --all-features
cargo check -p sotf-testkit --all-features
```

Engine integration tests look for a virtual audio device. Install
[BlackHole](https://existential.audio/blackhole/) or set
`AEQ_E2E_DEVICE='Your Device Name'` to use a specific device.

The engine's `test_*loopback` targets require a completed measurement when
`AEQ_E2E=1` or a device name is set. Use `AEQ_E2E_SAMPLE_RATE=96000` to
require a particular capture and playback rate. The test prints both endpoints,
channel counts and the selected rate. The ignored compressor test always
requires a working loopback when run explicitly.

## License

See the root workspace `LICENSE` file.

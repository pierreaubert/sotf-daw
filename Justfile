# --------------------------------------------------------- -*- just -*-
# sotf-daw: DAW core workspace (engine, plugins, MIDI, IAMF, drivers).
#
# Invoke from this directory so recipes resolve against sotf-daw/Cargo.toml.
# ----------------------------------------------------------------------

# Use `mbx` when installed, else plain `cargo` (mirrors ../math-audio).
cargo := `if command -v mbx >/dev/null 2>&1; then echo mbx; else echo cargo; fi`

_default:
	just --list

import 'crates/sotf-plugins/Justfile'
import 'crates/sotf-engine/Justfile'

# ----------------------------------------------------------------------
# VARIABLES
# ----------------------------------------------------------------------

# plugins-ffi's build script shells out to a nested `{{cargo}} metadata`, which
# needs registry write access unavailable in some sandboxes (see AGENTS.md).
# Workspace-wide passes skip it there; its own gates (qa-ffi = lint-ffi +
# test-ffi, defined in crates/plugins-ffi/Justfile) cover it on a normal
# host, and `qa` below includes qa-ffi so the aggregate gate cannot miss it.
ffi_exclude := "--exclude plugins-ffi"

# ----------------------------------------------------------------------
# TEST (same target names as sotf)
# ----------------------------------------------------------------------

[group('test')]
check:
	{{cargo}} check --workspace {{ffi_exclude}} --lib --bins --tests --examples

[group('test')]
test:
	{{cargo}} test --workspace {{ffi_exclude}} --lib --bins --tests --examples

[group('test')]
ntest:
	{{cargo}} nextest run --workspace {{ffi_exclude}} --lib --bins --tests --examples

# Deterministic DAW portion of ../sotf's PR tier.
[group('test')]
test-unit-core:
	{{cargo}} test -p sotf-testkit
	{{cargo}} test -p sotf-engine --no-default-features --lib
	{{cargo}} test -p sotf-plugins --lib --features qa

[group('test')]
test-integration-engine:
	{{cargo}} test -p sotf-engine --no-default-features --test decoder_integration_tests
	{{cargo}} test -p sotf-engine --no-default-features --test engine_manager_tests
	{{cargo}} test -p sotf-engine --no-default-features --test engine_types_tests

[group('test')]
test-device-fakes:
	{{cargo}} test -p sotf-engine --lib devices::tests

[group('test')]
test-realtime-safety:
	{{cargo}} test -p sotf-plugins --test realtime_allocation_tests
	{{cargo}} test -p sotf-plugins --test rt_safety_tests
	{{cargo}} test -p sotf-engine --test engine_allocation_tests
	{{cargo}} test -p sotf-engine --features playback-runtime-harness --test playback_runtime_allocation_tests

# Feature-gated sandbox end-to-end: real worker binary under the enforced
# Linux sandbox (Landlock + seccomp child-process denial). Not covered by
# `test` above, which uses default features.
[group('test')]
test-sandbox-e2e:
	{{cargo}} test -p sotf-host --features worker-test-backend,external-plugin-clap --test external_plugin_isolation

# ----------------------------------------------------------------------
# LINT (same target name as sotf)
# ----------------------------------------------------------------------

[group('lint')]
lint:
	{{cargo}} clippy --workspace {{ffi_exclude}} --all-targets -- -D warnings

# ----------------------------------------------------------------------
# QA (same target name as sotf: umbrella over the engine/plugin gates)
# ----------------------------------------------------------------------

[group('qa')]
qa: qa-plugins qa-engine qa-ffi

# ----------------------------------------------------------------------
# COVERAGE (same target names as sotf)
# ----------------------------------------------------------------------

# Requires: {{cargo}} install cargo-llvm-cov
[group('coverage')]
coverage:
	{{cargo}} llvm-cov --workspace {{ffi_exclude}} --lib --bins --tests --examples --lcov --output-path target/lcov.info

# Generates an HTML coverage report and opens it.
[group('coverage')]
coverage-html:
	{{cargo}} llvm-cov --workspace {{ffi_exclude}} --lib --bins --tests --examples --html --open

# Prints a text summary to stdout (fastest coverage recipe).
[group('coverage')]
coverage-summary:
	{{cargo}} llvm-cov --workspace {{ffi_exclude}} --lib --bins --tests --examples --text --summary-only

# Per-package report used by the coverage ratchet. Mirrors sotf's
# coverage-core for the crates that moved here (sotf-player stays in sotf).
[group('coverage')]
coverage-core:
	mkdir -p target/coverage
	{{cargo}} llvm-cov --package sotf-engine --no-default-features --lib --tests --json --summary-only --fail-under-lines 55 --output-path target/coverage/sotf-engine.json
	{{cargo}} llvm-cov --package sotf-plugins --lib --tests --features qa --json --summary-only --output-path target/coverage/sotf-plugins.json

# Removes stale coverage artifacts.
[group('coverage')]
coverage-clean:
	{{cargo}} llvm-cov clean

# ----------------------------------------------------------------------
# FORMAT (same target names as sotf)
# ----------------------------------------------------------------------

alias format := fmt

fmt:
	{{cargo}} fmt --all

# ----------------------------------------------------------------------
# CLEAN (same target name as sotf)
# ----------------------------------------------------------------------

# Unlike sotf's clean, this keeps the committed Cargo.lock.
clean:
	{{cargo}} clean
	find . -name '*~' -exec rm {} \; -print

# Changelog

## [Unreleased]

## [0.8.3] - 2026-12-13

### Fixed

- `sotf-engine`: frame-align playback ring-buffer capacity and silence prefill to prevent interleaved channel swaps/rotations.
- `sotf-engine`: use track chain `output_channels()` for timeline path delays, `track_buf` sizing, and channel-adapted mixing (including `MidiTrack::output_channels`).
- `sotf-engine`: respect `processing_bypassed` in `apply_plugin_update_once` and `apply_plugin_graph_update` so playback sample rate stays at `input_sample_rate` while bypassed.
- `sotf-engine`: forward `dsd_output` mode when validating `QueueNextCommand` sources so gapless DSD playback works when DSD decoding is enabled.
- `sotf-engine`: handle full-clip/shortened fade-outs and past-end positions without underflow in `Clip::fade_gain_at`.
- `sotf-engine`: terminate `TimelineProcessor::next_frame_into` on empty timelines (`duration == 0`) instead of looping infinitely, and reset full timeline state in `render_all`.
- `sotf-host`: resize `node_input_positions` and clear stale `exact_clock` on node addition so `reset()` / `set_playback_position()` / `reset_playback_position()` before `build()` no longer panic OOB.
- `sotf-host`: compute `DawHost::input_channels()` and `output_channels()` from graph entry/exit nodes rather than `chain_nodes` so `set_graph_plugin_order()` preserves audio geometry.
- `sotf-host`: validate adjacent node channel widths in `can_process_f64_chain_native()`.
- `sotf-host`: apply parameter automation in `process_f64_chain_native()`.
- `sotf-room-eq-graph`: lower `"gain"` plugins with `"invert": true` to signed diagonal matrices in linear RoomEQ chains (main, driver, and global).
- `plugins-bridge`: clamp stepped float denormalization to `[min, max]` in `ParamBridge::denormalize_value()` and require `min > 0.0` for `info().logarithmic`.
- `sotf-plugins`: validate `matrix` length before resizing in `create_matrix_plugin()` to prevent OOB panics on short payloads and silent truncation on oversized payloads.
- `driver-hal`: reject zero `sample_rate` in `SharedAudioBuffer::reconfigure_quiesced()` / `set_sample_rate(0)`.
- `sotf-iamf`: apply `output_gain` to demixed intermediate scalable layers in `ChannelRenderer::render_scalable()`.
- `sotf-streaming`: emit the HTTP/1.1 chunked-transfer terminator `0\r\n\r\n` on clean stream shutdown or format change in `PcmStreamServer`.
- `sotf-streaming`: accept implicit zero byte-range offsets in HLS `#EXT-X-MAP` tags per RFC 8216 §4.3.2.5.
- `sotf-midi`: return `None` instead of panicking OOB when decoding reserved UMP message types `0x8..=0xE`.
- `sotf-midi`: mask the channel nibble (`status & 0xF0 == 0x90`) in UMP `decode_voice1` to preserve `NoteOn` velocity 0 across channels 1–15.
- `sotf-midi`: recognize wire-parsed `NoteOff { channel: 0, note: 0, velocity: 0 }` in `hui::is_ping()`.
- `sotf-midi`: clear the completed half in `HuiFaderStream::push()` to prevent torn 14-bit fader values on subsequent moves.
- `sotf-midi`: encode and decode SysEx Identity Reply `family` and `model` as 7-bit-safe halves.
- `sotf-midi`: avoid modulo-256 truncation for wide integer parameter spans in `scaling_for_param()`.
- `sotf-plugin-binaural`: size the reflection delay line for `fft_size + hop_size` headstart and clamp reflection delays to causal history.
- `sotf-plugin-upmixer`: reblend target filters throughout decorrelation crossfade in velvet-noise mode and invalidate `prev_decorrelation_strength` on velvet parameter updates.
- `sotf-plugin-spectral-compressor`: validate all entries atomically in `apply_values()` to prevent `NaN` audio poisoning.
- `sotf-plugin-aae`: snap `bypass_mix` and output level smoothers to target on `reset()`.
- `sotf-plugin-aec`: snap `post_filter_mix` to `post_filter_mix_target` on `reset()` and `initialize()`.
- `sotf-plugin-mono-to-stereo`: snap `stereo_width` in `try_from_params` and configure `haas_delay_smoother` for the requested sample rate in `try_from_params_at_sample_rate`.
- `sotf-plugin-ab-compare`: respect `MixMode::Binary` and `selected_path` in `initialize()`.
- `sotf-plugin-multiband-compressor`: snap `xover_smoothers` to target frequencies on `reset()`.
- `sotf-plugin-multiband-compressor`: validate `makeup_gain`, `lookahead_ms`, and per-band dynamics parameters atomically in `set_parameter()` and `apply_values()`.
- `sotf-plugin-de-esser`: validate `apply_values()` atomically (preventing `NaN` poisoning and negative `range_db` gain boost) and enforce the post-drain freeze guard in `parametric_set_parameter()`.
- `sotf-plugin-eq`: use per-channel stage counts when updating band parameters and reject non-numeric band indices in `band_<...>_order`.
- `sotf-plugin-loudness-compensation`: make `apply_values()` order-independent and atomic for `(mode, auto_calibrated)` snapshots.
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


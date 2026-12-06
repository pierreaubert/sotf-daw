# sotf-iamf (lib: `sotf_iamf`)

Pure Rust IAMF (Immersive Audio Model and Formats) decoder implementing IAMF v1.1.0 bitstream parsing and rendering.

**Experimental.** The decoder plays LPCM, FLAC and AAC-LC substreams. Opening an Opus presentation returns an unsupported-codec error. [Supported layouts and limitations](RELEASE_SCOPE.md)

## Overview

Decodes IAMF bitstreams and renders to target speaker layouts. No C/C++ dependencies — reuses SOTF's Ambisonics decoder and speaker configs from `sotf-host`.

## Features

- **IAMF v1.1.0** bitstream parsing (OBU-based)
- Native signed 16-, 24- and 32-bit LPCM decoding in either byte order, plus FLAC and AAC-LC decoding through Symphonia
- **Ambisonics rendering** via `sotf-plugin-ambisonics`
- **Speaker layout rendering** to standard configurations
- Reusable element render buffers and per-unit substream PCM allocations
- **Bounded parsing**: leb128-derived counts are capped against remaining payload bytes and a hard 64 MiB ceiling

## Module Layout

- `codec/` — LPCM, FLAC and AAC-LC decoders
- `descriptors.rs` and `temporal.rs` — Descriptor and temporal-unit framing
- `renderer/` — Element rendering to target speaker layouts
- `mixer.rs` — Mix state for combining audio elements
- `types.rs` — IAMF bitstream types (descriptors, parameters, elements)
- `error.rs` — Error types (`IamfError`, `IamfResult`)

## Key Types

- `IamfDecoder` — Opens the stream, selects a presentation and renders interleaved PCM.

## Usage

```rust
use sotf_iamf::IamfDecoder;
use std::fs;
use std::io::Cursor;

let data = fs::read("audio.iamf")?;
let mut decoder = IamfDecoder::open(Cursor::new(&data))?;
let mut output = Vec::new();
let frames = decoder.decode_next_into(&mut output)?;
```

## Dependencies

- `sotf-host` — Speaker configurations and plugin infrastructure
- `sotf-plugin-ambisonics` — Ambisonics rendering

## Features

This crate has no feature flags. It is enabled in `sotf-engine` via the `iamf` feature.

## Testing

```bash
cargo test -p sotf-iamf --lib
cargo check -p sotf-iamf && cargo clippy -p sotf-iamf
```

## License

See the root workspace `LICENSE` file.

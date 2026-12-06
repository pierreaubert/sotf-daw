# sotf-iamf — v1.1.0 implementation scope

Pure-Rust IAMF v1.1.0 IA Sequence decoder: OBU parsing, substream codecs,
channel/scene rendering, and mix presentation. Verified against the
reference bitstreams in `tests/data/` (AOMediaCodec/iamf-tools
`iamf/cli/testdata/iamf`, see `tests/data/README.upstream.md`) by
`tests/corpus_conformance.rs`. Codec configuration follows the
[IAMF v1.1 codec definitions](https://aomediacodec.github.io/iamf/v1.1.0.html#codec-specific).

## Implemented

- **OBU framing + descriptors** — sequence header, codec config, channel
  and ambisonics audio elements, mix presentations, temporal units with
  parameter blocks and trimming, with optional temporal delimiters.
- **Codecs** — LPCM (signed 16-, 24- and 32-bit, big- or little-endian), FLAC (STREAMINFO carried in the
  codec config's FLAC metadata blocks, one raw frame per audio frame
  OBU), AAC-LC (AudioSpecificConfig, stereo/mono, 1024-sample frames).
  Opening an Opus presentation returns `UnsupportedCodec`.
- **Channel rendering** — discrete 1:1 routing plus the scalable
  pipeline: per-subblock demixing (`dmixp_mode` incl. per-frame mode
  updates), enhanced-sonic-head `w(k)` reconstruction, recon-gain
  smoothing, output-gain application.
- **Scene rendering** — mono and projection ambisonics modes.
- **Mix presentation** — v1.1 `num_layouts` loudness layouts with
  BS.2051 sound-system mapping, per-element and output MixGain with
  Step/Linear/Bezier animation across chained subblocks, runtime mix
  switching (`select_mix_presentation` rebuilds renderers + decoders),
  output-layout switching, seek with full state reset.
- **Conformance evidence** — `tests/corpus_conformance.rs` decodes the
  reference FLAC (bit-exact path) and 5.1 LPCM files end to end;
  FFmpeg-generated LPCM and FLAC streams reproduce all 98,304 samples per channel.
  Isolated 5.1 impulses match the libiamf stereo render within one 24-bit PCM unit;
  codec vectors in `src/codec/symphonia.rs` are verified against
  ffmpeg (FLAC bit-exact, AAC within 5e-8); Opus reference files assert
  clean `UnsupportedCodec` errors.

## Known gaps (not in scope)

- **Opus substream decoding** — the engine uses the same IAMF decoder
  and reports the unsupported codec.
- **Downmixing on layout mismatch** — 5.1 to stereo uses unity L/R,
  −3 dB center and same-side surrounds, and omits LFE. Other mismatched
  layouts that would drop channels are rejected. The 5.1 fallback is not
  a binaural or personalized headphone renderer.
- **Encryption / content protection** — not implemented at all: protected
  content is neither detected nor decrypted.
- **Expanded loudspeaker layouts** beyond the base table — unknown
  BS.2051 sound systems are accepted at parse but dropped from the
  layout list (rendering falls back to known layouts, else stereo)
  instead of rendered.
- **Streaming / live edge cases** — the decoder assumes complete
  temporal units; parameter-only units render silence (or zero frames
  when the codec declares no frame size).

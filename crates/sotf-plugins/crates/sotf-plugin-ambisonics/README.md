# sotf-plugin-ambisonics

Ambisonics Decoder — selectable regularized mode matching or AllRAD/VBAP decode from Higher-Order Ambisonics to speaker layouts.

## What It Does

Decodes ACN/SN3D Higher-Order Ambisonics (HOA) audio into speaker feeds using
one of two setup-time matrix builders. `mode_matching` uses a rank-revealing SVD
pseudoinverse of the physical loudspeaker spherical-harmonic matrix.
`allrad` decodes to a deterministic Fibonacci virtual sphere and projects each
virtual speaker to the physical layout with 2D pair or 3D triangle VBAP before
composing the final fixed matrix. Single-band processing applies only the selected fixed matrix to each input
frame.

## Features

- **Regularized mode matching**: Scale-relative SVD/Tikhonov decode with rank, condition, reconstruction-error, and peak-gain diagnostics
- **AllRAD/VBAP**: Virtual-sphere decode followed by setup-time physical-layout remapping; 64/96/128/256/384/512/512 virtual speakers for orders 1–7
- **Higher-Order Ambisonics**: Supports orders 1–7 (4, 9, 16, 25, 36, 49, or 64 ACN/SN3D channels)
- **Spherical harmonics**: Full SH evaluation for spatial processing
- **Layouts**: 5.1, 7.1, 5.1.2, 5.1.4, 7.1.2, 7.1.4, 9.1.4, and 9.1.6
- **Custom layouts**: User-defined loudspeaker geometry with validation, JSON persistence and decoder export

Input channels are ACN ordered and SN3D normalized; order `N` requires exactly
`(N+1)²` input channels. The decoder supports the existing named speaker layouts;
order 7 to those sparse outputs is rank-limited and does not reproduce all 64
independent spatial modes. LFE rows are always silent. Output channel order follows
the selected SOTF speaker layout. Structural parameter changes require the host
to construct and initialize a new plugin instance.

Dual-band mode uses a complementary LR4 split at 700 Hz: the basic matrix feeds
LF and exact max-rE degree weights feed HF. It requires a sample rate above
1400 Hz and has frequency-dependent crossover phase but no fixed host-compensated
latency. Scratch is fixed to two 64-sample frames, so validated host blocks have
no plugin-owned frame limit and allocate no callback memory.

Single-band mode drains immediately. In dual-band mode the native drain feeds
silence through the decoder in blocks of up to 256 frames. It stops after a block
with at least 256 consecutive quiet frames (all output channels at or below
1e-12 in magnitude), or after one second. The recursive crossover still reports
unknown zero-input support. The serial host uses the explicit cutoff when the
decoder changes channel count.

NaN and infinity reject the entire block before state mutation; subnormal values
are flushed to zero before the stateful crossover. Underdetermined or planar
layouts are decoded with a bounded minimum-norm solution and explicitly report
lost rank. Such layouts cannot reproduce every 3-D component, and decoded sums
are not peak normalized, so downstream processing must preserve headroom.

The `algorithm` structural choice defaults to `mode_matching` for serialized
compatibility. AllRAD uses the same ACN/SN3D conventions and keeps LFE silent;
irregular or underdetermined physical layouts fall back to bounded nearest
speaker projection for virtual directions outside the physical VBAP hull.

## Custom layouts

Selecting `target_layout: "custom"` (choice index 8, appended after the named
layouts) decodes to user-defined geometry carried by `CustomDecoderConfig`:
the standard parameter fields plus a required `custom_layout` object with a
name and 1–64 speakers in output-channel order. Each speaker needs a unique
label, azimuth in ±180°, elevation in ±90° and an LFE flag; LFE entries are
always decoded silent and ignored by the directional solve. Both matrices are
prepared transactionally at construction with the same regularized SVD/VBAP
helpers, max-rE weights and peak-gain bound (≤ 8.0) as named layouts, so a
failed preparation returns an error and the previous decoder keeps running.

`CustomLayout::export_json` / `import_json` persist geometry, and
`DecodeMatrix::export` snapshots a composed decoder (coefficients, algorithm,
dimensions, quality) for archival or comparison. The DSP supports up to 64
custom outputs; engine output admission stays at 16 channels until the shared
engine patch lands (see `audit/muse-parallel-2026-10-01/ambisonics/`).

## Architecture

```
src/
├── lib.rs                  # AmbisonicsDecoderPlugin
├── custom_layout.rs        # User-defined geometry + CustomDecoderConfig
├── decode_matrix.rs        # Decoding matrix computation
├── spherical_harmonics.rs  # SH evaluation
└── params.rs               # Parameters
```

## Testing

```bash
cargo test -p sotf-plugin-ambisonics
```

## License

Part of the SOTF (Sound of the Future) project.

## Normalization, covariance and layout diagnostics

ACN channels use `l*l + l + m`, with real SN3D harmonics, positive azimuth toward
left, and no Condon–Shortley phase. Each degree has squared basis norm one; its
full-sphere mean-square normalization is `1/(2*l+1)`. Direct sine/cosine evaluation
preserves small nonzero polar components that would disappear if cosine were
reconstructed by subtracting nearly equal squared values.

Mode matching is covariant when the scene and speaker geometry rotate together,
within stored-angle/matrix/audio precision. AllRAD uses a finite world-space
virtual grid, so its continuous rotation covariance is approximate. Directional
energy and velocity depend on geometry, order and max-rE weighting; a bounded
coefficient matrix alone does not establish spatial fidelity.

For mode matching, rank, condition and reconstruction error describe the physical
speaker harmonic solve. For AllRAD, they describe the virtual-sphere solve before
VBAP projection. Full virtual rank does not certify coverage by a sparse or
coincident physical array. Condition number excludes discarded singular modes;
check retained rank alongside it. Peak coefficient describes the actual composed
matrix, with a preparation bound of 8.0, and does not impose an output peak ceiling.

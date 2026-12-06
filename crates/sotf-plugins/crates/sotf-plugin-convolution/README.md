# sotf-plugin-convolution

SOTF realtime impulse-response convolution with uniform and non-uniform partitioned FFT backends.

Normal UPC/NUPC operation reports and preserves 1024 samples of latency, including while no IR is
loaded or a replacement is pending. The optional NUPC time-domain head reports zero latency.

## True-stereo routing

Enable the structural `true_stereo` option for a stereo input/output plugin and a four-channel IR.
IR channels must be ordered **LL, LR, RL, RR**, with the first letter identifying the input:
`wet_left = left * LL + right * RL`, `wet_right = left * LR + right * RR`, where `*` is convolution.
UPC, NUPC, and the NUPC direct head support this routing. Mix, gain, latency, and drain behavior
follow the same contracts as ordinary convolution.

The option defaults to `false`. Existing four-channel IR presets retain their original mapping:
left uses IR channel 0, right uses channel 1, and channels 2 and 3 are unused. True-stereo mode
requires exactly two plugin channels and exactly four loaded IR channels. It can also be selected
before loading an IR; the plugin then uses its normal latency-aligned dry path.

Factory JSON and engine presets persist `true_stereo`. Direct Rust callers can use
`from_params_with_routing(channels, sample_rate, params, true_stereo)`; the existing params struct
and `from_params` constructor retain their default routing. Changing the mode requires a
control-thread rebuild. The realtime scalar setter rejects mode changes.

See [usage examples](USAGE.md#true-stereo) for the channel map and configuration.

## Lifecycle

`tail_length()` reports a bound in output-rate frames, including that latency once. After a
history reset, the bound is `latency + longest_resampled_IR_length - 1`; with no IR it is the dry
delay alone. The getter uses cached scalar metadata and does not clone the active IR pointer.
While an asynchronous replacement is pending, it reports `Unknown`. Accepted replacements and
clears retain the prior bound and add the 128-frame held-output fade horizon, so a shorter IR
cannot prematurely stop a host that is still counting silence from earlier input. This can
over-report the tail after several live replacements; `reset()` clears that retained history.
`initialize()` ordinarily preserves DSP history; after accepted EOS it clears history and rearms
input together. A rate-change reload remains unknown until its prepared state is accepted.

IR decoding, resampling, FFT planning, and backend construction run off the audio thread. Async
requests are generation-tagged; failed or stale replacements leave the last-known-good IR active.
Old large states are reclaimed in the background. Use `load_status()` to distinguish idle, loading,
ready, and failed states.

The shared asynchronous loader permits at most four active workers and sixteen
queued, unprepared requests. IR selection and rate-change submission run on the
control thread. A full queue returns a retryable error immediately; an unavailable
loader also returns an error. Both refusals preserve the preceding request,
mailbox, generation, load status and live IR. Rejected rate initialization keeps
the preceding prepared clock and smoother timing. Callers must retry a refused
selection; it has not replaced the prior pending selection.

A later accepted selection, clear, successful synchronous `load_ir`, or plugin
destruction cancels earlier work. Workers skip cancelled queued requests before
file decoding or FFT planning. Preparation already underway may finish, then its
cancelled result is destroyed on that worker. The bounded queue can remain full
until a worker becomes available to remove cancelled requests. This bounds the
request backlog, not aggregate memory across arbitrary plugin instances; active
and prepared IRs still use the existing per-IR resource checks. Cancellation
never drops worker tokens or completion storage in process/drain/reset.

WAV, FLAC, and AIFF IRs are supported. The loader requires valid sample-rate metadata and enforces
32 channels, 30 seconds, and a 512 MiB estimated realtime-backend budget.

Resource admission follows the partition layout for both ordinary and true-stereo
routes. UPC counts every retained IR spectrum and each input channel's FDL. NUPC
counts shared IR spectra/plans once per used IR channel, then the history, delay,
head and FFT workspace for every mapped output. Fixed plugin buffers and the
existing planner/metadata allowances are included. Some large multichannel IRs
that passed the former sample-count estimate are now correctly refused before
FFT backend construction. The 512 MiB limit is unchanged.

This estimates persistent backend payload; it is not a peak RSS or aggregate
process-memory limit. Decoded/resampled copies, temporary preparation storage,
active/retired replacement overlap and other plugin instances require additional
memory. File metadata is checked before decoder construction: valid source rate,
at most 32 channels, at most 30 seconds, and at most 512 MiB of owned decoded-f32
sample-vector capacities. Known oversized frame counts are refused immediately.
Every decoded packet is checked before appending, so unknown or understated
length metadata cannot bypass the bound. Geometric reservations stop at the cap;
oversized input returns an error rather than a truncated impulse response.
Decoder/probe scratch and encoded packets remain outside this sample-buffer cap.
Backend admission follows bounded decoding and does not prove that a configuration
can meet the audio callback deadline.

## End of stream

Native `drain` emits zero-input continuation for the active UPC, NUPC, direct-head,
or inactive dry-delay path. The bound is the greater of `latency + IR length - 1`
and the remaining held-output replacement fade. Already-retired IRs do not add
another response; the native tail metadata can conservatively advertise more
history than this frozen stream actually retains. Latency is counted once.

Each call writes at most 1024 output frames and accepts any positive whole-frame
capacity. Only the returned prefix is written. Invalid rate, partial-frame or
insufficient-capacity calls leave the stream and destination unchanged. An
empty stream completes without entering EOS. The first valid drain freezes
control changes and new nonempty input until reset or successful initialize;
unchanged parameter writes remain accepted.

An asynchronous result, including one already ready when drain begins, remains
in its mailbox while the active response finishes. Workers cannot mutate active
DSP state. Reset permits ordinary processing to adopt the completion again.
Pending load metadata remains `Unknown` throughout this frozen drain.

The active state is an audio-owned Arc, so cold callbacks do not allocate an
ArcSwap reader slot. Replaced states move into existing background retirement
queues. Both consumed completion endpoints remain owned through process, drain,
and reset: releasing the receiver alone could free its message storage in the
callback. A subsequent control-thread load/clear or teardown releases them.

The engine's separate 4096-call drain limit can still reject long high-rate IRs
or multiple serial tails. This plugin makes bounded finite progress and does
not truncate its response to fit that policy.

## Admission-boundary load diagnostic

Run the explicit local release measurement with:

```bash
cargo run -p sotf-plugin-convolution --release --features qa --bin qa-convolution-load
```

The 63 geometry cases cover 48/96/192 kHz, 2/12/32 output channels with mono
and full-channel IRs, plus two-output/four-path true stereo. Each runs UPC,
NUPC, and a 257-tap direct head. It finds the longest equal-channel source IR
allowed by duration, decoded-buffer and backend admission, confirms the last
accepted and next refused length using real file preflight, then constructs
one candidate at a time. Discrete 32-channel fixtures use AIFF.

Complete host-adapter callbacks first populate the full IR history at 128
frames. Steady measurements use 128 and 512 frames for at least four largest
partition periods and 256 callbacks. Every phase reports raw physical and
reported-horizon misses, p50/p95/p99/max, finite output, allocations and frees.
There is no timing multiplier. Any miss, boundary mismatch or functional
failure makes the diagnostic exit nonzero after retaining all case results.

For each geometry, the diagnostic also feeds a channel-tagged impulse
through the host adapter and checks every output sample through the final IR
tap, including the plugin latency. The case result records the number of
frames compared, the maximum absolute error and the tolerance in `impulse`.
This comparison runs outside the timed callbacks.

Construction reports net and peak requested-allocation deltas during
`from_params_with_routing`, including temporary decoding/preparation. These
process-wide allocator deltas include background bookkeeping and are not RSS
or allocator usable-size bounds. Adapter preparation is outside that measured
construction interval. No device/native scheduling compliance is inferred.
The older `qa-convolution` target keeps its timing measurements diagnostic
and now labels its functional success separately from physical deadline misses.

The recorded local run in
[the load artifact](../../../../audit/artifacts/plugin-audit-20261018/convolution-maximum-load.json)
exits 1: 61/63 cases miss deadlines, with 51,122 misses across 532,086 callbacks.
All finite-output, callback heap and retained-estimate checks pass. The highest
construction requested-allocation delta is about 551 MiB, including temporary
preparation beyond the persistent payload estimate. These results establish a
measured capacity limitation; they do not justify enlarging deadlines or claiming
native compliance. Scheduling mitigation remains open; the worker/retirement
overlap validation below covers ownership with shorter IRs.

## Worker and retirement overlap regression

`cargo test -p sotf-plugin-convolution sustained_mixed_instance_switching`
runs 18 instances through a shared production worker pool and two shared
retirement queues. It covers ordinary and true-stereo UPC/NUPC/direct-head
routes, 2/12 outputs and 48/96 kHz, using real 4097-frame files. The test sends
9,216 burst selections while retirement is blocked, checks transactional queue
refusals and fenced live roots, then releases a separate reclaimer thread.
Every instance adopts an actual current failed decode without replacing its
live IR, and finally converges to a valid selected IR. Reset streams and complete
tails match fresh instances exactly, with zero callback allocations or frees.

The pool uses a dedicated instance of the production factory to isolate queue
saturation from other unit tests. Worker and reclaimer handles are joined before
fixture cleanup. This validates ownership and recovery; it does not establish
full-size simultaneous RSS or deadline compliance. Debug/release outcomes are
recorded in
[the overlap artifact](../../../../audit/artifacts/plugin-audit-20261018/convolution-worker-overlap.json).

### Real-input NUPC transforms

NUPC uses real forward/inverse transforms for each `N=2B` partition level and
stores only the `N/2+1` nonnegative-frequency bins in kernels, per-engine FDLs
and convolution sums. Interior bins are not doubled: these are convolution
coefficients, not a one-sided power spectrum. The inverse keeps its single
`1/N` normalization. A prepared real workspace holds the transform input/output;
FFT scratch is sized for the larger of forward and inverse requirements.

Partition plans, absolute offsets, direct-head taps, latency, output delays,
channel mapping and callback-thread execution remain unchanged. Floating-point
roundoff may change because the transform algorithm changes. Independent f64
convolution and existing host/EOF tests establish waveform accuracy; memory and
speed reductions do not by themselves establish callback deadlines.

The 512 MiB admission estimate deliberately retains its conservative full-complex
storage/plan allowance. The saved complex-buffer allowance also covers the new
real workspace, and tested materialized backends remain below that estimate.
Consequently the admitted source lengths and full load diagnostic matrix do not
change with this implementation. The estimate is an upper bound, not a statement
of actual half-spectrum storage or total process RSS.

Before level coalescing, the retained strict 63-geometry load run failed: 62 geometries and 48,377
physical deadline misses over 532,086 complete callbacks, versus the historical
61 geometries / 51,122 misses. Of 42 NUPC geometries, 39 record fewer misses and three the same count; the
additional failed geometry is an unchanged UPC route. The observations are not
an interleaved or controlled timing comparison. Every new case is finite and
has zero callback allocations/frees, unchanged admission boundary/latency and
retained requested bytes below the conservative estimate. NUPC retained backend
allocation is about 62.25–64.29% of the historical value at the same geometry;
these counters are not RSS or an aggregate process-memory bound. Large inline
FFT bursts and full maximum-load deadline compliance remain open.

### Coalesced equal-size NUPC levels

Preparation combines adjacent equal-block partition groups with contiguous IR
coverage into one runtime level. Both groups originally transformed identical
source blocks. Keeping the first offset and concatenating their IR partitions
lets older FDL spectra express the second group's delay, with one forward FFT,
one inverse FFT and one overlap-add accumulator per block size. Total partition
coverage and tap positions stay the same. Direct-head taps, public latency,
callback-thread execution and finite tail policy are unchanged.

The public partition planner and conservative admission estimate still describe
the original groups, so admitted workloads do not expand. Numerical comparisons
use the explicitly unmerged construction and independent f64 convolution; bit
identity with the earlier accumulation order is not required. Each current
renderer still has exact reset and callback-partition invariance. This reduces
redundant transforms and per-sample bookkeeping, but does not distribute a large
remaining FFT across callbacks or establish maximum-load deadline compliance.

With coalesced levels, the complete unchanged load matrix still fails in 59/63
geometries, with 45,578 physical misses over 532,086 callbacks. The preceding
real-FFT run failed in 62 geometries with 48,377 misses. Forty NUPC geometries
record fewer misses and two the same count; none record more. Retained NUPC
requested bytes are 58.06–81.66% of the preceding values. These are unmatched
local observations, not causal timing or native-device acceptance. All cases
remain finite and within the conservative retained-storage bound, with zero
callback allocations/frees. The shared linear-phase EQ 108-row matrix also
remains red: 28 failed rows / 9,237 misses. Both complete datasets and independent
consistency verifiers are retained under `audit/artifacts/plugin-audit-20261018/`.

### Direct-head accumulation

The zero-latency head retains its original causal taps and one circular history.
Each sample splits that history into two contiguous slices and computes reversed
four-lane dot products, then wraps the write position once. This removes per-tap
ring branches without adding persistent storage, latency or dependencies. The
portable Rust implementation permits compiler SIMD; final linked ARM64 release
profiling code contains packed multiplications. Accumulation order can change,
so accuracy is checked against f64 convolution across short, odd and lane-boundary
lengths, all history positions, reset and complete tails.

An explicit ignored-by-default diagnostic can be run with
`cargo test --release -p plugins-spatial direct_head_paired_callback_cost_abba -- --ignored --nocapture --test-threads=1`.
It compares the original scalar loop and current head in ABBA order using
preallocated, explicitly touched output buffers, populated history and 32-channel
128-frame callbacks. The captured 257/512-tap median p50 ratios are about
0.3045/0.3027 against the original loop, satisfying the predeclared 0.9 criterion.
These isolated wall-clock measurements do not include the rest of the plugin or
a device callback. The regular test suite skips the diagnostic; it is executed
separately for this optimization, while existing functional ignores are retained.

The complete unchanged direct-head load run remains red: 58/63 geometries and
43,261 physical misses over 532,086 callbacks, versus 59 / 45,578 in the prior
coalesced run. Direct-head cases total 2,379 misses versus 4,678: ten geometries
record fewer, ten equal and one more (23 to 24). These full-load comparisons are
unmatched wall-clock observations. Every case is finite, fits its conservative
retained-storage estimate and records zero callback allocations/frees. The
captured linear-phase EQ 28/108 failing-row result remains pending; its ordinary
path does not instantiate direct heads, and no new EQ load result is claimed.

### Real-input UPC transforms

Uniform convolution uses a real 2,048-point transform for each 1,024-frame
partition. Prepared IR spectra, channel FDLs and convolution sums store 1,025
nonnegative-frequency bins. A preallocated 2,048-float workspace holds transform
input/output; complex scratch covers both transform directions. DC and Nyquist
remain real, interior coefficients are not doubled, and overlap-add retains one
`1/2048` inverse normalization.

This preserves ordinary/cyclic and true-stereo routing, 1,024-frame latency,
callback partitioning, complete native tails, mix/gain timing and asynchronous
state ownership. Independent f64 DFT checks validate file-prepared spectra;
the existing direct-convolution, reset, routing, drain and callback heap tests
cover streaming behavior. Floating-point roundoff may differ.

The conservative full-complex admission arithmetic is deliberately retained.
Its spare complex-buffer allowance covers the real workspace, and real FFT
plans fit the existing planner/scratch reserve. Admitted source lengths and
all 63 load geometries stay unchanged. Smaller spectra reduce persistent
storage and multiply-accumulate work but do not distribute partition-boundary
bursts across callbacks or establish deadline compliance.

The complete UPC real-FFT load run still fails in 58/63 geometries, with 43,053
physical misses over the same 532,086 callbacks, versus 58 / 43,261 in the
preceding direct-head run. UPC misses total 40,164 versus 40,357, while unchanged
NUPC paths total 2,889 versus 2,904. Retained UPC requested bytes are about
50.09–50.17% of preceding values; these counters are not RSS. All cases remain
finite, heap-free in callbacks and within the unchanged retained estimate.
Historical timings are unmatched; maximum-load scheduling remains open. Full
raw results and their consistency verifier are retained in
`audit/artifacts/plugin-audit-20261018/upc-real-fft-*` and
`verify-upc-real-fft.py`. Linear-phase EQ has no new load acceptance result.

### Rejected tail-distribution candidate

An evaluated candidate prepared older-input UPC partitions during the existing
1,024-frame latency interval, then added the first partition at the boundary.
It reused existing buffers and passed waveform, full-tail, partial reset/reload,
heap and admission checks, at the cost of one extra inverse per multi-partition
output. It is not the production implementation.

The unchanged 63-case diagnostic recorded 54 failing geometries versus 58, but
69,510 physical misses versus 43,053 across the same 532,086 callbacks. Thirteen
UPC geometries recorded fewer misses, two equal and six more. Smaller p99 bursts
therefore did not establish deadline capacity: spreading work exposed sustained
over-budget callbacks in six heavy configurations. Historical local timings are
unmatched and do not establish causal or native-device behavior.

Production DSP and tests were restored exactly to the preceding real-FFT commit.
Candidate snapshots, regressions, patch and complete failed results remain under
`audit/artifacts/plugin-audit-20261018/upc-distributed-*`, with
`verify-upc-distributed.py`. Production capacity remains at the preceding red
baseline; the candidate is evidence for further throughput work, not acceptance.

### UPC partition scheduling

UPC now accumulates older IR partitions during the input interval. The newest
input partition is added at the 1,024-frame boundary, followed by one inverse
FFT per output channel. This retains the existing latency and uses a prepared
partial spectrum per output channel. Reset clears the partial spectra, and IR
replacement adopts a newly prepared set. The conservative memory admission
estimate and its boundaries are unchanged.

A local release run of the unchanged 63-case load diagnostic passed all
full-tail numerical and memory checks, with no callback allocations or frees.
The deadline gate still failed in 39 cases with 28,410 physical misses. In
particular, a 192 kHz, 12-output mono-IR case had a warm p95 of 920 microseconds
against a 667-microsecond physical budget. These measurements used a shared
host and do not establish native-device capacity.

### Staggered NUPC channel boundaries

Convolution prepares each ordinary NUPC channel/path with a fractional initial
block phase. Direct-head engines retain phase zero. For level size `B`, engine `i` of `C` begins with `floor(B*i/C)` zero
prehistory samples and the same output-queue cursor. Input and output block
epochs advance together; the leading zero prefix preserves absolute IR tap
placement and the original level latency plus output delay. Normal 1,024-frame
latency and the zero-latency direct head remain unchanged.

This separates transform boundaries across channel/path engines without adding
FFT plans, vector buffers, worker dispatch, or per-block transforms. The steady
transform rate is unchanged; shifting a boundary can place one extra transform
per level inside a finite interval. It does not reduce a single transform's
cost or the total steady multiply-accumulate work. Reset restores the prepared
phase, so replay and callback partitioning remain deterministic.

`NupcKernel::instantiate()` keeps phase zero. The explicit preparation-time
`instantiate_with_phase(index, count)` API requires `count > 0` and `index < count`.
Ordinary NUPC uses the mapped engine count, including all four true-stereo
paths. Direct-head engines and linear-phase EQ retain phase zero. Channel waveforms can differ by FFT roundoff
because block boundaries move. Independent f64 references cover dense and sparse
responses, complete support, extreme fractions and reset replay. Conservative
admission arithmetic, routing, automation, tail bounds and the strict 63-case
load workload remain unchanged.

The all-engine trial is retained but rejected: staggering direct heads raised
their misses from 2,364 to 3,547. Its complete 63-case run failed in 37 geometries
with 43,808 total misses. The selected ordinary-only policy keeps head phases
unchanged and still fails the full strict gate: 43/63 geometries and 42,605
physical misses across the same 532,086 callbacks, versus 58 / 43,053 previously.
Ordinary NUPC totals fall from 525 to 94 with no geometry recording more misses;
unchanged UPC totals 40,161 versus 40,164 and direct heads 2,350 versus 2,364.
All rows remain finite, callback heap-free and within unchanged estimates.

Policy selection used this development matrix. Timings are unmatched local
observations, not causal or native-device acceptance. Both full red matrices,
source hashes, the initial source snapshot and selection rationale are retained
under `audit/artifacts/plugin-audit-20261018/nupc-phase-*`, with
`verify-nupc-phase.py`. UPC, direct-head and remaining ordinary NUPC capacity
work stays open. Linear-phase EQ has no new maximum-load acceptance result.

### Power-of-two tail blocks with a direct head

A direct-head NUPC kernel selects the largest power-of-two base no greater than
both the requested block cap and the actual head length. The direct head keeps
every configured tap. For a 257-tap head, tail blocks start at 256 rather than
257 samples; the first level's output delay becomes one sample rather than zero,
so the first tail tap still occurs at sample 257. Larger tail levels keep the
same absolute-offset placement rule and one inverse normalization.

This changes internal tail partition geometry and can add a level near a size
boundary. It does not truncate or reshape the IR, add signal latency, alter head
samples, change channel routing, or move work to another thread. Ordinary NUPC
construction and the current phase policy are unchanged. Direct heads still use
phase zero; the earlier all-engine phase trial used the previous grid and is
retained separately.

The explicit public partition planner still honors its supplied base. Admission
retains the previous conservative planning arithmetic, limits and source-length
boundaries. The materialized backend can therefore differ from that model;
retained-allocation checks remain necessary. The old unmerged renderer and all
its waveform/tolerance assertions are retained; only the structural coalescing
expectation now describes the newly selected head grid. Independent f64 dense,
sparse and complete-tail references retain their existing gates.

The load diagnostic now queries the largest materialized block period, while
retaining the historical planning period as a floor. Steady phases use at least
four periods of the larger value and at least 256 callbacks; no horizon is
shortened. Each row reports legacy, actual and measured periods. This matters
near a head-grid size boundary, where a new final level can be larger than the
old planner predicted. Warm full-history counts and callback deadlines stay the
same. The first matched-horizon run is retained for historical comparison, but
does not certify four actual periods in those expanded geometries.

At the historical horizon, all 21 head geometries record fewer misses: 2,350
to 660 in total. That matched run fails in 41/63 geometries with 40,918 misses
over 532,086 callbacks. Twelve geometries have insufficient actual-period
coverage there. The strengthened final gate adds 30,600 callbacks across those
12 geometries, never shortens any case, and still exits 1: 43/63 failures and
40,949 physical misses over 562,686 callbacks, including 690 head misses.
Every row is finite, callback allocation/free-free and within its unchanged
conservative retained estimate.

The new grids can add levels and storage: matched head retained requested
bytes are about 1.049–1.701 times prior values. These are not RSS or aggregate
replacement-overlap bounds. Timing observations are unmatched and local, not
causal or native-device acceptance. Both full red datasets, the matched source
snapshots, period-coverage report and independent verifier are retained under
`audit/artifacts/plugin-audit-20261018/head-fft-selection-*` and
`verify-head-fft-selection.py`. Capacity and aggregate/native validation remain
open; no new linear-phase EQ maximum-load acceptance is claimed.

### Rejected final-tail sizing candidate

An evaluated candidate replaced oversized standalone final head-tail blocks with
smaller fitting blocks, retaining absolute offsets, direct taps and complete
support. It passed waveform, reset, heap and resource checks. A separate sharing
regression rejected an unconditional version that would split an existing FFT
pair; that variant is also retained as evidence.

The selected candidate lowered requested retained memory in changed head
geometries to about 67.5–69.6% of the preceding values. It failed the declared
historical head-miss guard: 932 misses versus 690. The complete fixed workload
recorded 50/63 failing geometries and 41,574 physical misses over 562,686
callbacks, versus 43 / 40,949 previously. Unchanged head controls also became
slower, so these unmatched observations do not establish a causal regression
or justify acceptance. Paired profiling is required before reconsidering it.

Production DSP and tests were restored exactly to the preceding commit. Candidate
source/test snapshots, both structural failures, the complete load results and
the replayable failed acceptance guard remain under
`audit/artifacts/plugin-audit-20261018/final-tail-*`, with
`verify-final-tail.py`. The verifier checks the rejection and exact restoration;
it does not turn the failed gate into acceptance.

The QA-only control improvement is retained: the prior untrimmed power-of-two
head-grid period is explicit in `baseline_largest_period_frames`. The measured
period is max(legacy, baseline, actual), preserving the established callback
count even if a future implementation prepares smaller blocks. Current
production timing remains the accepted preceding baseline; native and full
capacity work stay open.


### Controlled final-tail retry (2026-10-24)

The retry keeps frozen baseline and candidate constructors in one process and
runs seven preselected 48 kHz head geometries in ABBA order. It preserves all
70,656 callback durations, equal input/warm-up/output handling, and the untrimmed
four-period measurement horizon. Five changed geometries have aggregate median
kernel time 0.96678 times baseline; each is below baseline, while two unchanged
controls are within 0.5%. Complete measured output differs by at most 5.83e-10,
and controls replay exactly. This passes the predeclared isolated timing screen.
The manually executed diagnostic is ignored by default; it adds no CI timing gate.

The subsequent unchanged full plugin matrix still fails the original acceptance
guard: 1,365 head misses versus 690. It records 44/63 failing geometries and
42,136 physical misses across the same 562,686 callbacks. All outputs remain
finite, callback allocations/frees remain zero, and retained storage stays within
unchanged admission estimates. The 15 changed head cases retain about 67.5–69.6%
of preceding requested bytes. Six unchanged head controls record 259 misses
versus 220, so the historical full-run comparison remains observational.

The candidate is rejected again and production DSP is restored to `eab4937`.
The frozen paired diagnostic remains in `plugins-spatial` for future profiling;
its kernel throughput result does not establish full plugin or native deadlines.
Candidate validation passes 273 tests; restored validation passes 271, with eight
retained ignores including the two explicitly executed manual cost diagnostics.
Strict all-target QA Clippy, formatting and standard Convolution QA pass.
Raw trials, source hashes, full load data and the independently replayable failed
guard remain in `final-tail-paired-*` and `final-tail-retry-*`; reproduce their
checks with `verify-final-tail-paired.py` and `verify-final-tail-retry.py` in the
audit artifact directory. Maximum capacity remains open.

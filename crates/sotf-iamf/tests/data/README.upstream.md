# Small (<5kB) IAMF files

Filename                         | Contents                                                    | Duration     | Layout       | Encoding
-------------------------------- | ----------------------------------------------------------- | ------------ | ------------ | --------
noise_1024samp_5p1_opus.iamf     | White noise, same all channels                              | 1024 samples | 5.1          | Opus
noise_1024samp_stereo_flac.iamf  | White noise, different L/R                                  | 1024 samples | stereo       | FLAC
noise_3s_stereo_opus.iamf        | White noise, different L/R                                  | 3 seconds    | stereo       | Opus
tones_100ms_3OA_stereo_opus.iamf | Tones (Hz): 111, 222, 333... 999, 1111, 2222, 3333... 9999  | 100ms        | 3OA + stereo | Opus
tones_256samp_5p1_pcm.iamf       | Tone (Hz) L: 220, R: 202, C: 303, LFE: 65, Ls: 434, Rs: 616 | 256 samples  | 5.1          | PCM

## Stereo integer PCM regression vectors

The six `stereo_s*.iamf` files were generated locally with FFmpeg 9.1. Each
contains sixteen 48 kHz stereo frames alternating between (+0.25, −0.5) and
(−0.25, +0.5). To regenerate one file, substitute its integer width and
byte order for `24le` in the encoder name and output filename.

```sh
ffmpeg -f lavfi -i 'aevalsrc=0.25*(1-2*mod(n\,2))|-0.5*(1-2*mod(n\,2)):s=48000:d=0.000333333:c=stereo' \
  -map 0:a -c:a pcm_s24le \
  -stream_group 'type=iamf_audio_element:id=1:st=0,layer=ch_layout=stereo' \
  -stream_group 'type=iamf_mix_presentation:id=2:stg=0,submix=parameter_id=100:parameter_rate=48000|element=stg=0:parameter_id=101:parameter_rate=48000|layout=sound_system=stereo' \
  -f iamf stereo_s24le.iamf
```

## Isolated 5.1 loudspeaker impulses

FFmpeg 9.1 encoded `isolated_5p1_pcm.iamf` as 256 stereo-presentation frames
at 48 kHz. The four substreams carry L/R, Ls/Rs, center and LFE. Each speaker
has one positive impulse at 0.125 full scale. The six impulses occur at frames
32 (L), 56 (R), 80 (C), 104 (LFE), 128 (Ls) and 160 (Rs).

The stereo regression uses the nonzero 24-bit WAV samples from AOMedia
`iamfdec -i0 -o3 stereo.wav -s0 -d 24 -disable_limiter isolated_5p1_pcm.iamf`.
The explicit 5.1 render with `-s1` confirms the input channel identities.
[Reference decoder revision](https://github.com/AOMediaCodec/libiamf/tree/67eaf127c78e4ca02f84c187a1511e731a459ad4)

## Multi-frame lossless recordings

FFmpeg 9.1 encoded `ffmpeg_multiframe_pcm.iamf` and
`ffmpeg_multiframe_flac.iamf` from 2.048 seconds of stereo audio at 48 kHz.
The left channel contains a 220 Hz sine at 0.25 full scale. The right contains
a 347 Hz sine at 0.125 full scale. The original files contain 96 units without temporal
delimiters. Each checked-in prefix contains the first three complete audio units
(3,072 frames), cut at an OBU boundary without re-encoding.

# noiseextractor-core

The signal processing of [noiseextractor](https://github.com/gunterkoenigsmann/noiseextractor)
as a library: everything that does not need a window.

* **Background noise reduction that keeps sounds intact**: a soft spectral
  gain (Wiener or MMSE log-spectral amplitude, decision-directed SNR
  smoothing) with a gain floor, instead of a gate that eats attack, decay
  and the balance of partials. The noise spectrum is estimated adaptively
  or learned from a noise-only stretch.
* **Mark part of a sound, find the rest**: pitch tracking inside a marked
  time/frequency area, overtones and sub-harmonics that follow the pitch,
  resonances found by common modulation, noise bands for sounds without a
  pitch, and multi-channel direction checks (level difference, GCC-PHAT
  delay).
* **Find the same sound elsewhere**: spectro-temporal templates matched by
  normalised cross-correlation, pulse trains (crickets, trills, machines)
  matched by their rhythm.
* **Find out what a recording is made of**: non-negative matrix
  factorisation with a pattern of its own for the background noise.
* **A filter model** (`Project`, `Filter`) that combines soft masks of many
  filters, each with parts that can be switched off, saved as JSON project
  files (`*.nxp`).
* **A chunked background engine** that processes long recordings nearest
  to the user's focus first, with bounded memory use.
* **Audio I/O**: decoding of WAV, FLAC, MP3, AAC/ALAC in MP4 (Symphonia),
  Ogg Vorbis and Opus (libvorbis, libopus; mono or stereo), and streaming export to WAV, FLAC, Ogg Vorbis, MP3, Opus
  and ALAC. The C encoders (libvorbis, LAME, libopus) are compiled from
  vendored sources, so a C compiler and CMake are needed, but no system
  libraries.

All filters produce soft masks (gains between 0 and 1), so the output is
`ISTFT(X · G)` with `G` the combined mask of all enabled filters.

## Example

Reduce the background noise of a recording with the default project (whose
only filter is the noise reduction):

```rust
use noiseextractor_core::{engine, AudioData, Project};

// One second of a 440 Hz tone in white-ish noise, 16 kHz, mono.
let rate = 16_000;
let mut seed = 1u32;
let samples: Vec<f32> = (0..rate)
    .map(|i| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
        0.3 * (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() + 0.05 * noise
    })
    .collect();
let audio = AudioData::new(rate as u32, vec![samples]);
// Or: let audio = AudioData::load(std::path::Path::new("recording.flac"))?;

let project = Project::default();
let mut output = vec![Vec::new(); audio.channels.len()];
// Chunks of 64 STFT frames on 2 threads; they arrive in order.
engine::process_all(&audio, &project, 64, 2, |chunk| {
    for (out, block) in output.iter_mut().zip(&chunk.audio) {
        out.extend_from_slice(block);
    }
    Ok(())
})?;
assert_eq!(output[0].len(), audio.len());
# Ok::<(), anyhow::Error>(())
```

`noiseextractor-cli` (in the same repository) shows the rest: marking a
sound, discovering sounds, exporting with normalisation.

## License

LGPL-3.0-or-later (see `COPYING.LESSER` and `LICENSE`), so other programs
may use it as a library. The noiseextractor GUI, which is not published
here, is GPL-3.0-or-later.

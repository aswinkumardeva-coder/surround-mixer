# Surround Mixer

A 5.1 surround mixing app for Windows. It is aimed at hobbyists, but the audio fundamentals are done the professional way: standard channel order and speaker angles, constant-power panning, a high-quality resampler, and an audio callback that never locks or allocates.

You can monitor on a real 5.1 setup, or on ordinary stereo headphones through a binaural model.

## Features

- **Surround panner.** Pairwise constant-power panning at ITU-R BS.775 speaker angles, using SMPTE channel order (L R C LFE Ls Rs).
- **Multitrack playback.** Up to 16 mono or stereo files (MP3, WAV, FLAC, OGG, AAC). Each track has its own level, mute, solo, position and width.
- **Monitoring.**
  - Devices with 6 or more channels get true 5.1 output.
  - Stereo devices get either a binaural headphone mode (interaural time and level differences, head shadow, rear cue) or a plain ITU downmix, so you can check how your mix folds down.
- **Speaker and pan tests.** Play a tone on each speaker in turn, or sweep a tone around the room.
- **Resampling.** Files are converted to the device rate (48 kHz by default) with an offline windowed-sinc resampler.

## Status

Early and under active development. See the roadmap below.

## Build and run (Windows)

You need:

- [Rust](https://rustup.rs) (stable)
- Visual Studio Build Tools with **Desktop development with C++**
- WebView2 (already included in Windows 11)

```
cargo install tauri-cli --version "^2" --locked
cargo tauri dev        # run in development
cargo tauri build      # build the installer
```

The installer is written to `target\release\bundle\nsis\`.

Run the DSP tests with:

```
cargo test -p dsp
```

### Getting a prebuilt app

Pushing a tag such as `v0.1.0` makes GitHub Actions build the app and attach two files to a release:

- `Surround Mixer_x.y.z_x64-setup.exe`, the installer
- `SurroundMixer-portable-x64.exe`, the same app with no installer (just run it)

You can also run the **Build Windows installer** workflow by hand from the Actions tab and download the artifacts.

## Antivirus warnings

The app is not code-signed, so some antivirus tools (McAfee has been seen to) block the installer's temporary helper file, `nsis_tauri_utils.dll`. That file is part of the open-source Tauri installer tooling and is not part of this app's code. If your antivirus complains:

- Use the portable `.exe` instead of the installer.
- Or build from source with the steps above and check the code yourself.
- Or add an exclusion for the file or folder. Please don't turn your antivirus off.

## Project layout

```
crates/dsp      Panner, ITU downmix and binaural model (no allocation, no I/O)
crates/engine   Device output (cpal), file decoding (symphonia), resampler, mixer
src-tauri       Tauri app and the commands the UI calls
ui              Plain HTML/JS front end
```

## Roadmap

- [ ] Master section: six-channel meters, true-peak and loudness (ITU-R BS.1770 / EBU R128)
- [ ] Export to 24-bit 6-channel WAV (WAVE_FORMAT_EXTENSIBLE with the correct channel mask)
- [ ] Import of 5.1 files
- [ ] Automation of level and position, per-track EQ and dynamics
- [ ] Measured HRTF (SOFA) for headphone monitoring
- [ ] WASAPI exclusive mode and ASIO output

## Known limitations

- Only mono and stereo files can be imported.
- Stopping or restarting audio removes all tracks.
- The binaural mode is an approximation, not a measured HRTF.
- The master output is hard-clamped; there is no limiter yet.

## License

MIT. See [LICENSE](LICENSE).

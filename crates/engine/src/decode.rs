//! File decoding (symphonia) and offline sample-rate conversion (windowed sinc).

use std::f64::consts::PI;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Decode a mono or stereo file to interleaved stereo f32. Returns (samples, source rate).
pub fn decode_file(path: &str) -> Result<(Vec<f32>, u32), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = std::path::Path::new(path).extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("Unsupported or unreadable audio file: {e}"))?;
    let mut format = probed.format;

    let track = format.default_track().ok_or("No audio track found")?;
    let track_id = track.id;
    let rate = track.codec_params.sample_rate.ok_or("Unknown sample rate")?;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Unsupported codec: {e}"))?;

    let mut out: Vec<f32> = Vec::new();
    let mut sbuf: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => break,
            Err(e) => return Err(e.to_string()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let ch = spec.channels.count();
                if ch > 2 {
                    return Err(format!(
                        "This file has {ch} channels. Multichannel files are not supported yet. Use a mono or stereo file."
                    ));
                }
                if sbuf.is_none() {
                    sbuf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
                }
                let sb = sbuf.as_mut().unwrap();
                sb.copy_interleaved_ref(decoded);
                for fr in sb.samples().chunks_exact(ch) {
                    out.push(fr[0]);
                    out.push(if ch == 2 { fr[1] } else { fr[0] });
                }
            }
            Err(Error::DecodeError(_)) => continue, // skip a corrupt frame
            Err(e) => return Err(e.to_string()),
        }
    }
    if out.is_empty() {
        return Err("No audio could be decoded from this file".into());
    }
    Ok((out, rate))
}

/// High-quality offline resampler for interleaved stereo: 32-tap Blackman-Harris
/// windowed sinc, 512 phases with linear interpolation between phases.
pub fn resample_stereo(input: Vec<f32>, from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return input;
    }
    const A: isize = 16; // taps each side
    const PH: usize = 512;
    let taps = (2 * A) as usize;
    let ratio = from as f64 / to as f64; // input samples per output sample
    let fc = (to as f64 / from as f64).min(1.0) * 0.96; // cutoff, relative to input Nyquist

    let mut tab = vec![0f32; (PH + 1) * taps];
    for p in 0..=PH {
        let frac = p as f64 / PH as f64;
        let mut sum = 0.0f64;
        let mut row = vec![0f64; taps];
        for k in 0..taps {
            let d = (1 - A + k as isize) as f64 - frac;
            let x = fc * d;
            let sinc = if x.abs() < 1e-12 { 1.0 } else { (PI * x).sin() / (PI * x) };
            let t = PI * d / A as f64;
            let win = 0.35875 + 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() + 0.01168 * (3.0 * t).cos();
            row[k] = fc * sinc * win;
            sum += row[k];
        }
        for k in 0..taps {
            tab[p * taps + k] = (row[k] / sum) as f32;
        }
    }

    let n_in = input.len() / 2;
    let n_out = (n_in as f64 / ratio) as usize;
    let mut out = vec![0f32; n_out * 2];
    for o in 0..n_out {
        let pos = o as f64 * ratio;
        let i = pos.floor() as isize;
        let fph = (pos - i as f64) * PH as f64;
        let p = (fph as usize).min(PH - 1);
        let t = (fph - p as f64) as f32;
        let t0 = &tab[p * taps..(p + 1) * taps];
        let t1 = &tab[(p + 1) * taps..(p + 2) * taps];
        let base = i - A + 1;
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for k in 0..taps {
            let j = base + k as isize;
            if j < 0 || j as usize >= n_in {
                continue;
            }
            let w = t0[k] + (t1[k] - t0[k]) * t;
            let ju = j as usize;
            l += input[2 * ju] * w;
            r += input[2 * ju + 1] * w;
        }
        out[2 * o] = l;
        out[2 * o + 1] = r;
    }
    out
}

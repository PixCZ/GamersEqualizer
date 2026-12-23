//! Quiet pauses offline: runs a chat recording through the stream APO's path (Silero VAD on a mono
//! downmix, RNNoise, 10 ms blocks, then `VoiceGate`
//! with its lookahead), so the first word after a pause and the quiet in the pauses can be measured
//! without a call or a new APO install. 48 kHz WAV only.
//!
//!   cargo run --release -p gamersequalizer-common --example gate_sim -- <chat.wav> [out.wav]
//!     [--voice_gate_db 30] [--voice_gate_lookahead_s 0.04] [--voice_gate_prob 0.1] [--<any DuckTuning name> v]
//!
//! Prints, for every speech onset after a pause (the level crosses a threshold halfway between the
//! recording's noise floor and its speech level, after 300 ms below it): how many dB quieter the
//! first 150 ms of the word come out than they went in (0 = untouched), and how long after the onset
//! the detector said speech. The summary gives the pauses' reduction. `out.wav` is the gated audio,
//! shifted back by the lookahead so it lines up with the input.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gamersequalizer_common::ducking::{DuckTuning, VoiceGate};
use rnnoise2::DenoiseState;
use silero_vad::Vad48k;

const RATE: u32 = 48_000;
/// The engine's period: the APO sees 10 ms blocks.
const BLOCK: usize = 480;
/// 300 ms of quiet before a level crossing counts as an onset; the word is judged over 150 ms.
const QUIET_BLOCKS: usize = 30;
const WORD_BLOCKS: usize = 15;

fn main() -> ExitCode {
  match run() {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => {
      eprintln!("{e}");
      ExitCode::FAILURE
    }
  }
}

fn run() -> Result<(), String> {
  let usage = "usage: gate_sim <chat.wav> [out.wav] [--<DuckTuning name> value]...";
  let mut tuning = DuckTuning { voice_gate_db: 30.0, ..DuckTuning::DEFAULT };
  let (mut args, mut positional) = (std::env::args().skip(1), Vec::new());
  while let Some(arg) = args.next() {
    match arg.strip_prefix("--") {
      Some(name) => {
        let value: f32 = args.next().and_then(|v| v.parse().ok()).ok_or(format!("--{name} needs a number; {usage}"))?;
        if !tuning.set(name, value) {
          return Err(format!("--{name}: unknown tuning name or value out of range"));
        }
      }
      None => positional.push(PathBuf::from(arg)),
    }
  }
  let mut positional = positional.into_iter();
  let Some(input) = positional.next() else { return Err(usage.to_string()) };
  let out_path = positional.next();
  let (channels, samples) = read_wav(&input)?;
  println!("tuning: {:?}", tuning.non_default());

  // The APO's path: the detector on the block as it comes, the gate on the same block.
  let mut vad = Vad48k::new().map_err(|e| format!("voice detector: {e}"))?;
  let mut second = DenoiseState::new().map_err(|e| format!("second voice detector: {e}"))?;
  let mut gate = VoiceGate::new(RATE as f32, channels);
  let (mut prob, mut out, mut flags) = (0.0f32, samples.clone(), Vec::new());
  for (n, block) in out.chunks_exact_mut(BLOCK * channels).enumerate() {
    let mono = downmix(block, channels);
    vad.process(&mono, |p| prob = p);
    let speech = prob >= tuning.speech_prob || prob >= tuning.voice_gate_prob;
    flags.push(speech);
    let now = n as u64 * 100_000; // 10 ms blocks in 100 ns units
    let frame: Vec<f32> = mono.iter().map(|x| x * 32768.0).collect();
    gate.hear_second(second.voice_probability(&frame));
    gate.process(block, channels, prob, now, &tuning);
  }

  // What comes out at frame i + delay is what went in at frame i.
  let delay = if tuning.voice_gate_db > 0.0 { (tuning.voice_gate_lookahead_s * RATE as f32) as usize } else { 0 };
  let (input_mono, output_mono) = (downmix(&samples, channels), downmix(&out, channels));
  let levels: Vec<f32> = input_mono.as_chunks::<BLOCK>().0.iter().map(|b| db(energy(b))).collect();
  let mut sorted = levels.clone();
  sorted.sort_by(f32::total_cmp);
  let at = |q: f32| sorted.get(((sorted.len() as f32 - 1.0) * q) as usize).copied().unwrap_or(-120.0);
  let (floor, speech_level) = (at(0.1), at(0.9));
  let threshold = floor + 0.5 * (speech_level - floor);
  println!("levels: noise floor {floor:.1} dB, speech {speech_level:.1} dB, onset threshold {threshold:.1} dB");

  let (mut losses, mut shown) = (Vec::new(), 0);
  for (b, level) in levels.iter().enumerate() {
    let quiet_before =
      b >= QUIET_BLOCKS && levels.iter().skip(b - QUIET_BLOCKS).take(QUIET_BLOCKS).all(|l| *l < threshold);
    if *level < threshold || !quiet_before {
      continue;
    }
    let (start, len) = (b * BLOCK, WORD_BLOCKS * BLOCK);
    let (Some(word_in), Some(word_out)) =
      (input_mono.get(start..start + len), output_mono.get(start + delay..start + delay + len))
    else {
      continue;
    };
    let loss = db(energy(word_out)) - db(energy(word_in));
    let detected = flags.iter().enumerate().skip(b).take(30).find(|(_, f)| **f).map(|(k, _)| (k - b) as f32 * 10.0);
    let detected = detected.map_or("not within 300 ms".to_string(), |ms| format!("+{ms:.0} ms"));
    if shown < 40 {
      println!("onset {:7.2} s: first 150 ms {loss:+5.1} dB, detector {detected}", start as f32 / RATE as f32);
      shown += 1;
    }
    losses.push(loss);
  }
  losses.sort_by(f32::total_cmp);
  let q = |p: f32| losses.get(((losses.len() as f32 - 1.0) * p) as usize).copied().unwrap_or(0.0);
  let lost = losses.iter().filter(|l| **l < -3.0).count();
  println!(
    "onsets: {} | first 150 ms: median {:+.1} dB, worst {:+.1} dB, more than 3 dB quieter: {} ({:.0} %)",
    losses.len(),
    q(0.5),
    q(0.0),
    lost,
    100.0 * lost as f32 / losses.len().max(1) as f32
  );

  // The pauses far from any speech (1 s after the last loud block, up to the next one).
  let (mut e_in, mut e_out, mut n) = (0.0f64, 0.0f64, 0usize);
  let mut since_loud = 0usize;
  for (b, level) in levels.iter().enumerate() {
    since_loud = if *level >= threshold { 0 } else { since_loud + 1 };
    let next_loud = levels.iter().skip(b).take(10).any(|l| *l >= threshold);
    let start = b * BLOCK;
    if since_loud < 100 || next_loud {
      continue;
    }
    if let (Some(i), Some(o)) =
      (input_mono.get(start..start + BLOCK), output_mono.get(start + delay..start + delay + BLOCK))
    {
      (e_in, e_out, n) = (e_in + f64::from(energy(i)), e_out + f64::from(energy(o)), n + 1);
    }
  }
  if n > 0 {
    println!(
      "pauses (1 s after speech): {n} blocks, {:+.1} dB",
      10.0 * ((e_out / n as f64).max(1e-12)).log10() - 10.0 * ((e_in / n as f64).max(1e-12)).log10()
    );
  } else {
    println!("pauses (1 s after speech): none in this recording");
  }

  if let Some(path) = out_path {
    let aligned: Vec<f32> = out.iter().skip(delay * channels).copied().collect();
    write_wav(&path, channels, &aligned)?;
    println!("wrote {}", path.display());
  }
  Ok(())
}

fn downmix(samples: &[f32], channels: usize) -> Vec<f32> {
  samples.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect()
}

/// Mean square.
fn energy(samples: &[f32]) -> f32 {
  samples.iter().map(|x| x * x).sum::<f32>() / samples.len().max(1) as f32
}

fn db(mean_square: f32) -> f32 {
  10.0 * mean_square.max(1e-12).log10()
}

fn read_wav(path: &Path) -> Result<(usize, Vec<f32>), String> {
  let mut reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
  let spec = reader.spec();
  if spec.sample_rate != RATE {
    return Err(format!("{}: {} Hz; gate_sim reads 48 kHz only (resample it first)", path.display(), spec.sample_rate));
  }
  let samples: Result<Vec<f32>, _> = match spec.sample_format {
    hound::SampleFormat::Float => reader.samples::<f32>().collect(),
    hound::SampleFormat::Int => {
      let scale = 1.0 / (1u64 << (spec.bits_per_sample.max(1) - 1)) as f32;
      reader.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect()
    }
  };
  let channels = usize::from(spec.channels.clamp(1, 8));
  Ok((channels, samples.map_err(|e| format!("{}: {e}", path.display()))?))
}

fn write_wav(path: &Path, channels: usize, samples: &[f32]) -> Result<(), String> {
  let spec = hound::WavSpec {
    channels: channels as u16,
    sample_rate: RATE,
    bits_per_sample: 32,
    sample_format: hound::SampleFormat::Float,
  };
  let err = |e: hound::Error| format!("{}: {e}", path.display());
  let mut writer = hound::WavWriter::create(path, spec).map_err(err)?;
  for sample in samples {
    writer.write_sample(*sample).map_err(err)?;
  }
  writer.finalize().map_err(err)
}

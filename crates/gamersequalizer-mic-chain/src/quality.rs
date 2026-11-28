//! Objective speech-quality scores for the reports, test-only (nothing here ships). All three are
//! Microsoft's and estimate listener ratings, 1-5:
//! - DNSMOS P.835 (noise suppressors): SIG = the voice's distortion, BAK = the noise left,
//!   OVRL = overall. Runs at 16 kHz, so it hears only up to 8 kHz.
//! - SIGMOS P.804 (full-band 48 kHz speech quality): COL, DISC, LOUD, NOISE, REVERB, SIG, OVRL.
//! - AECMOS 48 kHz (echo cancellers): the echo left, and every other degradation.
//!
//! Ports of `DNSMOS/dnsmos_local.py`, `ICASSP2024/sigmos/sigmos.py`, and
//! `AECMOS/AECMOS_local/aecmos.py` (© Microsoft Corporation, MIT:
//! `test_data/quality/LICENSE-MIT-Microsoft`), checked against them
//! (`test_dnsmos_matches_the_python_original`, `test_aecmos_matches_the_python_original`).
//! Models, sources and licences: `test_data/quality/README.md`.

use std::f64::consts::PI;
use std::fmt;

use rustfft::FftPlanner;
use rustfft::num_complex::{Complex32, Complex64};
use tract_onnx_23::pb::attribute_proto::AttributeType;
use tract_onnx_23::pb::{AttributeProto, ModelProto};
use tract_onnx_23::prelude::*;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/quality");
/// DNSMOS rates 9.01 s at 16 kHz (upstream `INPUT_LENGTH`), one window per second.
const DNSMOS_WINDOW: usize = 144_160;
const DNSMOS_HOP: usize = 16_000;
/// SIGMOS 48 kHz STFT: 20 ms window (960), 10 ms hop (480), 481 bins.
const SIGMOS_DFT: usize = 960;
const SIGMOS_HOP: usize = 480;
const SIGMOS_BINS: usize = SIGMOS_DFT / 2 + 1;
/// AECMOS: only the first 20 s count (upstream `max_len`).
const AECMOS_MAX: usize = 20 * 48_000;
const AECMOS_FFT: usize = 1536;
const AECMOS_MELS: usize = 160;
/// Rows of the scenario marker appended to each signal's spectrogram (ones, then zeros).
const AECMOS_MARK_ROWS: usize = 20;

pub(crate) struct Dnsmos {
  state: TypedSimpleState,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DnsmosScore {
  pub sig: f32,
  pub bak: f32,
  pub ovrl: f32,
}

pub(crate) struct Sigmos {
  proto: ModelProto,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SigmosScore {
  pub col: f32,
  pub disc: f32,
  pub loud: f32,
  pub noise: f32,
  pub reverb: f32,
  pub sig: f32,
  pub ovrl: f32,
}

/// Who talks in the rated clip (AECMOS weighs the echo and the voice by it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Talk {
  /// Only the user: no far end playing.
  NearEnd,
  /// Only the far end (the speakers): everything left in the output is echo.
  FarEnd,
  Double,
}

pub(crate) struct Aecmos {
  proto: ModelProto,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AecmosScore {
  pub echo: f32,
  pub other: f32,
}

impl Dnsmos {
  pub(crate) fn load() -> Self {
    let model = tract_onnx_23::onnx()
      .model_for_path(format!("{DIR}/dnsmos_sig_bak_ovr.onnx"))
      .unwrap()
      .with_input_fact(0, f32::fact([1, DNSMOS_WINDOW]).into())
      .unwrap();
    Self { state: model.into_optimized().unwrap().into_runnable().unwrap().spawn().unwrap() }
  }

  /// Scores 48 kHz audio: the mean over every 9.01 s window, one per second (a shorter clip is
  /// repeated until it fills one, as upstream does).
  pub(crate) fn score_48k(&mut self, x: &[f32]) -> DnsmosScore {
    let mut audio = to_16k(x);
    assert!(!audio.is_empty(), "nothing to rate");
    while audio.len() < DNSMOS_WINDOW {
      audio.extend_from_within(..);
    }
    // Upstream: int(floor(len / fs) - INPUT_LENGTH) + 1, int() truncating towards zero.
    let windows = ((audio.len() / DNSMOS_HOP) as f64 - 9.01).trunc() as i64 + 1;
    let mut sum = [0.0f64; 3];
    let mut n = 0;
    for w in 0..windows.max(0) as usize {
      // Upstream ends window w at int((w + 9.01) * fs), which rounds one sample short for
      // w = 7..=23, 119..=122, ... and then skips that window; so does this, to give its scores.
      let end = ((w as f64 + 9.01) * DNSMOS_HOP as f64) as usize;
      if end - w * DNSMOS_HOP < DNSMOS_WINDOW {
        continue;
      }
      let Some(window) = audio.get(w * DNSMOS_HOP..end) else { continue };
      let input = Tensor::from_shape(&[1, DNSMOS_WINDOW], window).unwrap();
      let out = self.state.run(tvec![input.into()]).unwrap();
      let raw = out[0].try_as_plain_ram().unwrap();
      let raw = raw.as_slice::<f32>().unwrap();
      // Upstream's polynomial fits from the raw outputs to P.835 scores (non-personalized).
      let fit = |[a, b, c]: [f64; 3], x: f32| a * (x as f64).powi(2) + b * x as f64 + c;
      sum[0] += fit([-0.08397278, 1.22083953, 0.0052439], raw[0]);
      sum[1] += fit([-0.13166888, 1.60915514, -0.39604546], raw[1]);
      sum[2] += fit([-0.06766283, 1.11546468, 0.04602535], raw[2]);
      n += 1;
    }
    let mean = |s: f64| (s / n.max(1) as f64) as f32;
    DnsmosScore { sig: mean(sum[0]), bak: mean(sum[1]), ovrl: mean(sum[2]) }
  }
}

impl Sigmos {
  pub(crate) fn load() -> Self {
    let mut proto = tract_onnx_23::onnx().proto_model_for_path(format!("{DIR}/sigmos_48k_1697718653.onnx")).unwrap();
    // Upstream's `If_53` checks whether the pooled tensor has trailing dim 1 and squeezes it
    // (`[1, 640, 1] -> [1, 640]`). tract rejects `If` nodes whose branches differ in rank, so
    // inline its `then_branch` directly (always taken for multi-frame clips).
    let graph = proto.graph.as_mut().unwrap();
    let pos = graph.node.iter().position(|n| n.op_type == "If").unwrap();
    let if_node = graph.node.remove(pos);
    let out_name = if_node.output[0].clone();
    let mut injected = if_node.attribute.into_iter().find(|a| a.name == "then_branch").and_then(|a| a.g).unwrap().node;
    if let Some(last) = injected.last_mut() {
      last.output[0] = out_name;
    }
    for (k, node) in injected.into_iter().enumerate() {
      graph.node.insert(pos + k, node);
    }
    Self { proto }
  }

  /// Scores a full-band 48 kHz clip (`sigmos.py` STFT + power-law compression `0.3`).
  pub(crate) fn score_48k(&self, signal: &[f32]) -> SigmosScore {
    assert!(!signal.is_empty(), "nothing to rate");
    let last_frame = match signal.len() % SIGMOS_HOP {
      0 => SIGMOS_HOP,
      r => r,
    };
    let pad_left = SIGMOS_DFT - SIGMOS_HOP;
    let pad_right = SIGMOS_DFT - last_frame;
    let mut padded = Vec::with_capacity(pad_left + signal.len() + pad_right);
    padded.resize(pad_left, 0.0f32);
    padded.extend_from_slice(signal);
    padded.resize(padded.len() + pad_right, 0.0f32);

    let win: Vec<f32> =
      (0..SIGMOS_DFT).map(|i| (0.5 * (1.0 - (2.0 * PI * i as f64 / SIGMOS_DFT as f64).cos())).sqrt() as f32).collect();
    let frames = (padded.len() - SIGMOS_DFT) / SIGMOS_HOP + 1;
    let fft = FftPlanner::<f32>::new().plan_fft_forward(SIGMOS_DFT);
    let mut buf = vec![Complex32::default(); SIGMOS_DFT];
    let mut feat = vec![0.0f32; 3 * frames * SIGMOS_BINS];
    for t in 0..frames {
      let start = t * SIGMOS_HOP;
      for (b, (&s, &w)) in buf.iter_mut().zip(padded[start..start + SIGMOS_DFT].iter().zip(&win)) {
        *b = Complex32::new(s * w, 0.0);
      }
      fft.process(&mut buf);
      for (f, c) in buf.iter().take(SIGMOS_BINS).enumerate() {
        let x2 = (c.re * c.re + c.im * c.im).max(1e-12);
        let mag = x2.powf(0.15);
        let scale = x2.powf(-0.35);
        let idx = t * SIGMOS_BINS + f;
        feat[idx] = mag;
        feat[frames * SIGMOS_BINS + idx] = c.re * scale;
        feat[2 * frames * SIGMOS_BINS + idx] = c.im * scale;
      }
    }

    let plan = tract_onnx_23::onnx()
      .model_for_proto_model(&self.proto)
      .unwrap()
      .with_input_fact(0, f32::fact([1, 3, frames, SIGMOS_BINS]).into())
      .unwrap()
      .into_optimized()
      .unwrap()
      .into_runnable()
      .unwrap();
    let inp = Tensor::from_shape(&[1, 3, frames, SIGMOS_BINS], &feat).unwrap();
    let out = plan.run(tvec![inp.into()]).unwrap();
    let scores = out[0].try_as_plain_ram().unwrap();
    let s = scores.as_slice::<f32>().unwrap();
    SigmosScore { col: s[0], disc: s[1], loud: s[2], noise: s[3], reverb: s[4], sig: s[5], ovrl: s[6] }
  }
}

impl Aecmos {
  pub(crate) fn load() -> Self {
    let mut proto =
      tract_onnx_23::onnx().proto_model_for_path(format!("{DIR}/aecmos_48k_Run_1668423760_Stage_0.onnx")).unwrap();
    // Its last Squeeze ([1, 1, 2] -> [2]) has no `axes` (ONNX: drop every 1); tract's opset-9
    // Squeeze needs them.
    let graph = proto.graph.as_mut().unwrap();
    let squeeze = graph.node.iter_mut().find(|n| n.op_type == "Squeeze" && n.attribute.is_empty()).unwrap();
    squeeze.attribute.push(AttributeProto {
      name: "axes".into(),
      r#type: AttributeType::Ints as i32,
      ints: vec![0, 1],
      ..AttributeProto::default()
    });
    Self { proto }
  }

  /// Scores an echo canceller's output `out` for the far-end `reference` and the `mic` it got,
  /// all 48 kHz and time-aligned (the first 20 s count; the shortest sets the length).
  pub(crate) fn score(&self, talk: Talk, reference: &[f32], mic: &[f32], out: &[f32]) -> AecmosScore {
    let len = reference.len().min(mic.len()).min(out.len()).min(AECMOS_MAX);
    assert!(len > AECMOS_FFT, "too short to rate");
    let (near_alone, far_alone) = (talk == Talk::NearEnd, talk == Talk::FarEnd);
    let mel = MelSpectrogram::new();
    let marked = |x: &[f32], one: f32| {
      let mut rows = mel.power_db_scaled(&x[..len]);
      rows.extend(std::iter::repeat_n(vec![one; AECMOS_MELS], AECMOS_MARK_ROWS));
      rows.extend(std::iter::repeat_n(vec![0.0; AECMOS_MELS], AECMOS_MARK_ROWS));
      rows
    };
    let signals = [
      marked(reference, if near_alone { 0.0 } else { 1.0 }),
      marked(mic, if far_alone { 0.0 } else { 1.0 }),
      marked(out, 1.0),
    ];
    let frames = signals[0].len();
    let flat: Vec<f32> = signals.iter().flatten().flatten().copied().collect();
    let feats = Tensor::from_shape(&[1, 3, frames, AECMOS_MELS], &flat).unwrap();
    let h0 = Tensor::zero::<f32>(&[4, 1, 96]).unwrap();
    let plan = tract_onnx_23::onnx()
      .model_for_proto_model(&self.proto)
      .unwrap()
      .with_input_fact(0, f32::fact([1, 3, frames, AECMOS_MELS]).into())
      .unwrap()
      .with_input_fact(1, f32::fact([4, 1, 96]).into())
      .unwrap()
      .into_optimized()
      .unwrap()
      .into_runnable()
      .unwrap();
    let out = plan.run(tvec![feats.into(), h0.into()]).unwrap();
    let scores = out[0].try_as_plain_ram().unwrap();
    let scores = scores.as_slice::<f32>().unwrap();
    AecmosScore { echo: scores[0], other: scores[1] }
  }
}

impl fmt::Display for DnsmosScore {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(f, "SIG {:.2} BAK {:.2} OVRL {:.2}", self.sig, self.bak, self.ovrl)
  }
}

impl fmt::Display for SigmosScore {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(
      f,
      "COL {:.2} DISC {:.2} LOUD {:.2} NOISE {:.2} REV {:.2} SIG {:.2} OVRL {:.2}",
      self.col, self.disc, self.loud, self.noise, self.reverb, self.sig, self.ovrl
    )
  }
}

impl fmt::Display for AecmosScore {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(f, "echo {:.2} other {:.2}", self.echo, self.other)
  }
}

/// 48 -> 16 kHz: a 241-tap Blackman-windowed sinc low-pass at 7.4 kHz (flat to ~6.9 kHz, -74 dB
/// from ~8 kHz; upstream's librosa uses soxr, the scores agree within the tests' tolerance),
/// then every third sample. Zero phase: sample j is input sample 3j.
fn to_16k(x: &[f32]) -> Vec<f32> {
  const TAPS: usize = 241;
  const HALF: usize = TAPS / 2;
  let fc = 7_400.0 / 48_000.0;
  let mut h: Vec<f64> = (0..TAPS)
    .map(|i| {
      let n = i as f64 - HALF as f64;
      let sinc = if n == 0.0 { 2.0 * fc } else { (2.0 * PI * fc * n).sin() / (PI * n) };
      let w = 2.0 * PI * i as f64 / (TAPS - 1) as f64;
      sinc * (0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos())
    })
    .collect();
  let gain: f64 = h.iter().sum();
  h.iter_mut().for_each(|c| *c /= gain);
  (0..x.len().div_ceil(3))
    .map(|j| {
      let center = 3 * j;
      let mut acc = 0.0f64;
      for (k, c) in h.iter().enumerate() {
        if let Some(s) = (center + k).checked_sub(HALF).and_then(|i| x.get(i)) {
          acc += *s as f64 * c;
        }
      }
      acc as f32
    })
    .collect()
}

/// librosa's `melspectrogram(sr=48000, n_fft=1537, hop_length=768, n_mels=160)` then
/// `(power_to_db(ref=np.max) + 40) / 40`, as AECMOS was trained: periodic Hann, centred frames
/// padded by reflection (librosa 0.9; 0.10 pads with zeros), Slaney mel scale and norm.
struct MelSpectrogram {
  window: Vec<f64>,
  /// One row of FFT-bin weights per mel band.
  weights: Vec<Vec<f64>>,
}

impl MelSpectrogram {
  const N: usize = AECMOS_FFT + 1;
  const HOP: usize = AECMOS_FFT / 2;

  fn new() -> Self {
    let (n, sr) = (Self::N, 48_000.0);
    let window = (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / n as f64).cos()).collect();
    let bins: Vec<f64> = (0..=n / 2).map(|k| k as f64 * sr / n as f64).collect();
    let (lo, hi) = (hz_to_mel(0.0), hz_to_mel(sr / 2.0));
    let edges: Vec<f64> =
      (0..AECMOS_MELS + 2).map(|i| mel_to_hz(lo + (hi - lo) * i as f64 / (AECMOS_MELS + 1) as f64)).collect();
    let weights = (0..AECMOS_MELS)
      .map(|m| {
        let (left, center, right) = (edges[m], edges[m + 1], edges[m + 2]);
        let norm = 2.0 / (right - left);
        bins
          .iter()
          .map(|f| {
            let up = (f - left) / (center - left);
            let down = (right - f) / (right - center);
            up.min(down).max(0.0) * norm
          })
          .collect()
      })
      .collect();
    Self { window, weights }
  }

  /// One row of 160 values per frame.
  fn power_db_scaled(&self, x: &[f32]) -> Vec<Vec<f32>> {
    let (n, hop, pad) = (Self::N, Self::HOP, Self::N / 2);
    assert!(x.len() > pad, "too short for the reflection padding");
    let len = x.len() as i64;
    let at = |i: i64| -> f64 {
      let j = if i < 0 {
        -i
      } else if i >= len {
        2 * (len - 1) - i
      } else {
        i
      };
      x[j as usize] as f64
    };
    let fft = FftPlanner::<f64>::new().plan_fft_forward(n);
    let frames = 1 + (x.len() + 2 * pad - n) / hop;
    let mut buf = vec![Complex64::default(); n];
    let mut mel = Vec::with_capacity(frames);
    for t in 0..frames {
      let start = (t * hop) as i64 - pad as i64;
      for (k, (b, w)) in buf.iter_mut().zip(&self.window).enumerate() {
        *b = Complex64::new(at(start + k as i64) * w, 0.0);
      }
      fft.process(&mut buf);
      let power: Vec<f64> = buf.iter().take(n / 2 + 1).map(|c| c.norm_sqr()).collect();
      mel.push(self.weights.iter().map(|w| w.iter().zip(&power).map(|(a, p)| a * p).sum::<f64>()).collect::<Vec<_>>());
    }
    // power_to_db(ref=np.max, amin=1e-10, top_db=80).
    let peak = mel.iter().flatten().fold(1e-10f64, |m, v| m.max(*v));
    let to_db = |v: f64| 10.0 * v.max(1e-10).log10() - 10.0 * peak.log10();
    let top = mel.iter().flatten().map(|v| to_db(*v)).fold(f64::MIN, f64::max);
    mel.iter().map(|row| row.iter().map(|v| ((to_db(*v).max(top - 80.0) + 40.0) / 40.0) as f32).collect()).collect()
  }
}

/// Slaney's mel scale (librosa's default, `htk=False`): linear to 1 kHz, logarithmic above.
fn hz_to_mel(f: f64) -> f64 {
  let logstep = 6.4f64.ln() / 27.0;
  if f < 1000.0 { f * 3.0 / 200.0 } else { 15.0 + (f / 1000.0).ln() / logstep }
}

fn mel_to_hz(m: f64) -> f64 {
  let logstep = 6.4f64.ln() / 27.0;
  if m < 15.0 { m * 200.0 / 3.0 } else { 1000.0 * (logstep * (m - 15.0)).exp() }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::ai_denoiser::tests::read_wav_48k;

  /// An echo of `x`: 10 ms late, 10 dB down, a little low-passed (a speaker in a room, crudely).
  fn echo_of(x: &[f32]) -> Vec<f32> {
    let mut y = vec![0.0f32; x.len()];
    let mut lp = 0.0f32;
    for (i, out) in y.iter_mut().enumerate().skip(480) {
      lp += 0.5 * (x[i - 480] - lp);
      *out = 0.316 * lp;
    }
    y
  }

  /// What a good canceller leaves: white noise at about -70 dBFS RMS (AECMOS rates each signal
  /// against its own peak, so a merely quieter echo would rate the same as the echo).
  fn noise_floor(len: usize) -> Vec<f32> {
    let mut state = 1u32;
    (0..len)
      .map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((state >> 8) as f32 / 16_777_216.0 * 2.0 - 1.0) * 0.000_548
      })
      .collect()
  }

  /// Python originals on the same input: DNSMOS on `speech_clean.wav`, upstream's
  /// `dnsmos_local.py` logic (`test_data/quality/reference.py`).
  #[test]
  fn test_dnsmos_matches_the_python_original() {
    let s = Dnsmos::load().score_48k(&read_wav_48k("speech_clean.wav"));
    let want = [3.553, 4.175, 3.292];
    eprintln!("DNSMOS speech_clean: {s}");
    for (got, want) in [s.sig, s.bak, s.ovrl].iter().zip(want) {
      assert!((got - want).abs() < 0.05, "{s} vs Python {want:?}");
    }
  }

  /// Keyboard noise under the voice: lower BAK and OVRL than the clean voice.
  #[test]
  fn test_dnsmos_hears_keyboard_noise() {
    let clean = read_wav_48k("speech_clean.wav");
    let keys: Vec<f32> = ["1-137-A-32.wav", "1-53501-A-32.wav", "1-61212-A-32.wav"]
      .iter()
      .flat_map(|f| read_wav_48k(f))
      .cycle()
      .take(clean.len())
      .collect();
    let noisy: Vec<f32> = clean.iter().zip(&keys).map(|(s, k)| s + 0.5 * k).collect();
    let mut dnsmos = Dnsmos::load();
    let (c, n) = (dnsmos.score_48k(&clean), dnsmos.score_48k(&noisy));
    eprintln!("clean {c} | with keys {n}");
    assert!(c.bak > n.bak + 0.5 && c.ovrl > n.ovrl + 0.3, "clean {c} | with keys {n}");
  }

  /// Full-band 48 kHz SIGMOS on clean speech vs keyboard noise under the voice.
  #[test]
  fn test_sigmos_hears_keyboard_noise_at_48k() {
    let clean = read_wav_48k("speech_clean.wav");
    let keys: Vec<f32> = ["1-137-A-32.wav", "1-53501-A-32.wav", "1-61212-A-32.wav"]
      .iter()
      .flat_map(|f| read_wav_48k(f))
      .cycle()
      .take(clean.len())
      .collect();
    let noisy: Vec<f32> = clean.iter().zip(&keys).map(|(s, k)| s + 0.5 * k).collect();
    let sigmos = Sigmos::load();
    let (c, n) = (sigmos.score_48k(&clean), sigmos.score_48k(&noisy));
    eprintln!("SIGMOS clean {c} | with keys {n}");
    for score in [c.col, c.disc, c.loud, c.noise, c.reverb, c.sig, c.ovrl] {
      assert!((1.0..=5.0).contains(&score), "out-of-range SIGMOS score: {c}");
    }
    assert!(c.noise > n.noise + 0.5 && c.ovrl > n.ovrl + 0.3, "clean {c} | with keys {n}");
  }

  /// The far end alone over `speech_clean.wav`'s echo: an untouched echo rates far worse than a
  /// cancelled one, and both match the Python original (`reference.py`).
  #[test]
  fn test_aecmos_matches_the_python_original() {
    let far = read_wav_48k("speech_clean.wav");
    let mic = echo_of(&far);
    let aecmos = Aecmos::load();
    let (kept, gone) =
      (aecmos.score(Talk::FarEnd, &far, &mic, &mic), aecmos.score(Talk::FarEnd, &far, &mic, &noise_floor(mic.len())));
    eprintln!("AECMOS far end alone: echo kept {kept} | cancelled {gone}");
    let want = [[1.482, 4.995], [4.901, 5.000]];
    for (got, want) in [kept, gone].iter().zip(want) {
      assert!((got.echo - want[0]).abs() < 0.05 && (got.other - want[1]).abs() < 0.05, "{got} vs Python {want:?}");
    }
    assert!(gone.echo > kept.echo + 1.0, "kept {kept} | cancelled {gone}");
  }
}

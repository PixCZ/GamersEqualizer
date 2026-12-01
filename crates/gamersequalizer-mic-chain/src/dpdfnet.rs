//! DPDFNet-2 48 kHz (Ceva-IP, Apache-2.0): DeepFilterNet2 with dual-path RNN blocks. Strongest
//! noise suppression (~48-53 dB in pauses), at ~3x DeepFilterNet 3's chain CPU (~7-8 % of a core).
//! Port of upstream's `dpdfnet.StreamEnhancer`: the ONNX graph takes one spectrum frame plus a
//! flat state vector (feature normalisation + RNN states); the Vorbis STFT (960 / 480) and the
//! overlap-add run here. Runs on tract 0.23, the same build as the DeepFilterNet 3 fork.

mod gru_kernel;

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::io::Cursor;
use std::sync::Arc;

use crate::frame_fifo::{FrameInput, FrameOutput};

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx_23::prelude::*;
use tract_onnx_23::tract_core::internal::{bail, format_err};

/// The model file, embedded so the APO (inside audiodg) never reads from disk.
static MODEL_ONNX: &[u8] = include_bytes!("../models/dpdfnet2_48khz_hr.onnx");
const WIN: usize = 960;
pub const HOP: usize = 480;
const BINS: usize = WIN / 2 + 1;
/// The enhanced spectrum of frame t belongs to input frame t - 4 (measured: 2400 samples =
/// 480 STFT overlap + 4 hops on whole 480-sample blocks; an unaligned block adds one primed hop
/// of 480 = 2880). The dry signal for the strength blend is delayed by the same 4 hops, else it
/// would comb-filter.
/// The STFT overlap is the HOP zeros `in_buf` starts with, so a frame runs as soon as one hop
/// arrives, like DeepFilterNet 3. Waiting for a full window instead would add another hop on
/// unaligned blocks, whereas `FrameOutput` already tracks the +1 hop for both paths together.
const LOOKAHEAD_HOPS: usize = 4;
/// Added latency on whole 480-sample blocks, 48 kHz samples (`test_measured_latency_matches_constants`).
pub const LATENCY_SAMPLES: usize = (WIN - HOP) + LOOKAHEAD_HOPS * HOP;
/// Speech band used to measure how hard DPDFNet attenuated a frame: 100 Hz .. 4 kHz (bins 2..80
/// at 50 Hz/bin), ignoring DC rumble and > 4 kHz mechanical keyboard clicks. The resulting scalar
/// gain is applied uniformly across the full spectrum before iFFT to preserve voice timbre.
const TAIL_BAND_START: usize = 2;
const TAIL_BAND_LEN: usize = 78;
/// Smooth knee below which deeply suppressed frames (pauses at -50 dB: r << 0.08) move by < 1.5 dB.
const TAIL_KNEE: f32 = 0.08;
/// Cap on per-frame wet lift (~+8 dB) so a quiet edge frame never jumps.
const TAIL_MAX_SCALE: f32 = 2.5;

pub struct DpdfEngine {
  /// One run state for the engine's lifetime: `plan.run()` would build a fresh one per 10 ms
  /// frame. Each run still allocates inside tract (a known exception, see `architecture.md`).
  runner: TypedSimpleState,
  init_state: Vec<f32>,
  state: Tensor,
  /// Reused `[1, 1, BINS, 2]` input tensor (avoids a per-frame allocation when tract drops its ref).
  input_buf: Arc<Tensor>,
  r2c: Arc<dyn RealToComplex<f32>>,
  c2r: Arc<dyn ComplexToReal<f32>>,
  scratch: Vec<Complex32>,
  window: Vec<f32>,
  time_buf: Vec<f32>,
  spec: Vec<Complex32>,
  /// Sliding analysis window: WIN samples, one every HOP.
  input: FrameInput,
  overlap: Vec<f32>,
  /// Input delayed by LOOKAHEAD_HOPS hops, aligned with the enhanced output.
  dry: VecDeque<f32>,
  /// Delayed 100 Hz .. 4 kHz input energy and `pre_gain` per hop, aligned with `spec_e` (t - 4).
  dry_band_energy: [f32; LOOKAHEAD_HOPS],
  dry_pre_gain: [f32; LOOKAHEAD_HOPS],
  dry_band_pos: usize,
  output: FrameOutput,
  error_logged: bool,
}

impl DpdfEngine {
  /// Parses and optimises the embedded model (~120 ms).
  pub fn load() -> Result<Self, String> {
    Self::try_load(df::f16_weights::wanted()).map_err(|e| format!("{e:#}"))
  }

  /// Process samples in place without pre-gain or tail recovery (raw model + optional dry mix).
  #[cfg(test)]
  pub fn process(&mut self, samples: &mut [f32], atten_lim: Option<f32>) {
    self.process_with(samples, atten_lim, 1.0, 1.0);
  }

  /// Process samples in place; `atten_lim` = share of the dry signal mixed back in (None = full
  /// suppression), `pre_gain` = linear input boost removed on output (keeps quiet voices above
  /// DPDFNet's internal floor), `tail_alpha` in `0.5..=1.0` = pre-OLA speech-band tail recovery
  /// exponent (1.0 = off). Output length == input length (whole 480-sample blocks add no FIFO lag;
  /// an unaligned block switches once to one primed hop).
  pub(crate) fn process_with(&mut self, samples: &mut [f32], atten_lim: Option<f32>, pre_gain: f32, tail_alpha: f32) {
    let pre_gain = if pre_gain.is_finite() && pre_gain > 0.0 { pre_gain } else { 1.0 };
    let tail_alpha = if tail_alpha.is_finite() { tail_alpha.clamp(0.5, 1.0) } else { 1.0 };
    self.output.begin_block(samples.len(), self.input.pending());
    self.input.push_scaled(samples, pre_gain);
    let mut hop = [0.0f32; HOP];
    while self.input.window().is_some() {
      let out_pre_gain = if let Some(slot) = self.dry_pre_gain.get_mut(self.dry_band_pos) {
        std::mem::replace(slot, pre_gain)
      } else {
        pre_gain
      };
      let ok = match self.run_frame(&mut hop, out_pre_gain, tail_alpha) {
        Ok(()) => true,
        Err(e) => {
          if !self.error_logged {
            log::error!("[Denoise] DPDFNet frame failed, passing audio through: {e:#}");
            self.error_logged = true;
          }
          self.overlap.fill(0.0);
          false
        }
      };
      let inv_pre = 1.0 / out_pre_gain;
      for (wet, x) in hop.iter().zip(self.input.window().unwrap_or_default().iter().take(HOP)) {
        // Pop before push so `self.dry` never exceeds its `LOOKAHEAD_HOPS * HOP` capacity.
        let dry = self.dry.pop_front().unwrap_or(0.0) * inv_pre;
        self.dry.push_back(*x);
        self.output.push(match (ok, atten_lim) {
          (false, _) => {
            if dry.is_finite() {
              dry
            } else {
              0.0
            }
          }
          (true, Some(lim)) => wet * (1.0 - lim) + dry * lim,
          (true, None) => *wet,
        });
      }
      self.input.advance();
    }
    self.output.drain_into(samples);
  }

  /// Cold start: the recurrent state back to `init_state`, written into the current tensor (no
  /// allocation, so a pause flush can use it), and fresh buffers.
  pub fn reset(&mut self) {
    let cleared = match self.state.try_as_plain_ram_mut() {
      Ok(mut ram) => match ram.as_slice_mut::<f32>() {
        Ok(s) if s.len() == self.init_state.len() => {
          s.copy_from_slice(&self.init_state);
          true
        }
        _ => false,
      },
      Err(_) => false,
    };
    if !cleared {
      self.state = tensor1(&self.init_state); // not a plain f32 state of that size: rebuild it
    }
    self.restart();
  }

  /// Fresh buffers, but the recurrent state kept: after a pause the model resumes warm (a cold
  /// state over-suppresses the first ~100 ms of speech).
  pub fn restart(&mut self) {
    self.input.clear();
    self.overlap.fill(0.0);
    self.dry.clear();
    self.dry.resize(LOOKAHEAD_HOPS * HOP, 0.0);
    self.dry_band_energy.fill(0.0);
    self.dry_pre_gain.fill(1.0);
    self.dry_band_pos = 0;
    self.output.clear();
  }

  /// Match a buffered stand-in when waking mid-stream on an unaligned host.
  pub fn prime(&mut self) {
    self.output.prime();
  }

  /// Parses the embedded ONNX model up to the decluttered typed graph, plus the initial state.
  fn load_decluttered() -> TractResult<(TypedModel, Vec<f32>)> {
    let onnx = tract_onnx_23::onnx();
    let proto = onnx.proto_model_for_read(&mut Cursor::new(MODEL_ONNX))?;
    let meta = |key: &str| proto.metadata_props.iter().find(|p| p.key == key).map(|p| p.value.as_str());
    if let Some(sr) = meta("sample_rate")
      && sr != "48000"
    {
      bail!("unexpected model sample rate {sr}");
    }
    let floats = |key: &str| -> TractResult<Vec<f32>> {
      meta(key)
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().parse::<f32>().map_err(|e| format_err!("metadata {key}: {e}")))
        .collect()
    };
    let size: usize = meta("state_size").ok_or_else(|| format_err!("metadata state_size missing"))?.parse()?;
    let (erb, spec) = (floats("erb_norm_init")?, floats("spec_norm_init")?);
    if erb.len() + spec.len() > size {
      bail!("norm init ({} + {}) exceeds state size {size}", erb.len(), spec.len());
    }
    // Layout from upstream: [erb_norm | spec_norm | RNN states (zeros)].
    let init_state: Vec<f32> =
      erb.iter().chain(&spec).copied().chain(std::iter::repeat_n(0.0, size - erb.len() - spec.len())).collect();

    let mut model = onnx
      .model_for_proto_model(&proto)?
      .with_input_fact(0, f32::fact([1, 1, BINS, 2]).into())?
      .with_input_fact(1, f32::fact([size]).into())?
      .into_typed()?
      .into_decluttered()?;
    gru_kernel::seed_grus_every_call(&mut model);
    Ok((model, init_state))
  }

  /// `f16`: store the matrix-vector weights as f16 (`df::f16_weights`).
  fn try_load(f16: bool) -> TractResult<Self> {
    let (mut model, init_state) = Self::load_decluttered()?;
    gru_kernel::project_gru_seqs(&mut model)?;
    model = model.into_decluttered()?;
    if f16 {
      let saved = df::f16_weights::convert(&mut model)?;
      log::info!("[DPDFNet] weights as f16, {saved} bytes saved");
    }
    let mut opt = model.into_optimized()?;
    gru_kernel::normalize_const_strides(&mut opt)?;
    gru_kernel::replace_gru_seq_64(&mut opt)?;
    let plan = opt.into_runnable()?;

    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(WIN);
    let c2r = planner.plan_fft_inverse(WIN);
    let scratch = vec![Complex32::default(); r2c.get_scratch_len().max(c2r.get_scratch_len())];
    // Vorbis window (upstream `vorbis_window`); its square is power-complementary at 50 %.
    let window = (0..WIN)
      .map(|i| {
        let s = (0.5 * PI * (i as f32 + 0.5) / (WIN as f32 / 2.0)).sin();
        (0.5 * PI * s * s).sin()
      })
      .collect();
    let mut engine = Self {
      runner: plan.spawn()?,
      state: tensor1(&init_state),
      init_state,
      input_buf: Arc::new(Tensor::zero::<f32>(&[1, 1, BINS, 2])?),
      r2c,
      c2r,
      scratch,
      window,
      time_buf: vec![0.0; WIN],
      spec: vec![Complex32::default(); BINS],
      input: FrameInput::new(WIN, HOP),
      overlap: vec![0.0; WIN],
      dry: VecDeque::with_capacity(LOOKAHEAD_HOPS * HOP),
      dry_band_energy: [0.0; LOOKAHEAD_HOPS],
      dry_pre_gain: [1.0; LOOKAHEAD_HOPS],
      dry_band_pos: 0,
      output: FrameOutput::new(HOP),
      error_logged: false,
    };
    engine.reset();
    Ok(engine)
  }

  /// One model step on the input's next window; writes the next HOP finished (unscaled) samples.
  fn run_frame(&mut self, hop: &mut [f32; HOP], out_pre_gain: f32, tail_alpha: f32) -> TractResult<()> {
    let input = self.input.window().unwrap_or_default();
    for ((dst, x), w) in self.time_buf.iter_mut().zip(input).zip(&self.window) {
      *dst = x * w;
    }
    let r2c_res = self.r2c.process_with_scratch(&mut self.time_buf, &mut self.spec, &mut self.scratch);
    let cur_band_e = if r2c_res.is_ok() {
      let e = speech_band_energy(&self.spec);
      if e.is_finite() { e } else { 0.0 }
    } else {
      0.0
    };
    let dry_band_e = if let Some(slot) = self.dry_band_energy.get_mut(self.dry_band_pos) {
      std::mem::replace(slot, cur_band_e)
    } else {
      0.0
    };
    self.dry_band_pos = (self.dry_band_pos + 1) % LOOKAHEAD_HOPS;
    r2c_res.map_err(|e| format_err!("{e}"))?;

    let input_tensor = Arc::make_mut(&mut self.input_buf);
    for ([re, im], c) in
      input_tensor.try_as_plain_ram_mut()?.as_slice_mut::<f32>()?.as_chunks_mut::<2>().0.iter_mut().zip(&self.spec)
    {
      *re = c.re;
      *im = c.im;
    }
    let state = std::mem::replace(&mut self.state, tensor0(0f32));
    let outputs = match self.runner.run(tvec![TValue::from_const(Arc::clone(&self.input_buf)), state.into()]) {
      Ok(o) => o,
      Err(e) => {
        self.state = tensor1(&self.init_state); // the state moved into the failed run
        return Err(e);
      }
    };
    let mut outputs = outputs.into_iter();
    let (Some(spec_e), Some(state_out)) = (outputs.next(), outputs.next()) else {
      self.state = tensor1(&self.init_state);
      bail!("model returned fewer than 2 outputs");
    };
    self.state = state_out.into_tensor();

    let spec_e = spec_e.into_tensor();
    let e = spec_e.try_as_plain_ram()?;
    let e = e.as_slice::<f32>()?;
    for (c, [re, im]) in self.spec.iter_mut().zip(e.as_chunks::<2>().0) {
      *c = Complex32::new(*re, *im);
    }
    // Gentle pre-OLA tail recovery: DPDFNet cuts soft word tails and low-SNR syllables harder than
    // DeepFilterNet 3 even at high pause suppression. Lifting frames that retain partial speech
    // energy (r > TAIL_KNEE) before iFFT + Vorbis overlap-add recovers soft syllables with smooth
    // crossfades while deeply suppressed pauses (r << TAIL_KNEE) move by < 1.5 dB.
    if tail_alpha < 0.999 {
      let wet_band_e = speech_band_energy(&self.spec);
      if dry_band_e.is_finite()
        && wet_band_e.is_finite()
        && dry_band_e > 1e-14
        && wet_band_e > 1e-14
        && wet_band_e < dry_band_e
      {
        let r = (wet_band_e / dry_band_e).sqrt();
        if r > 0.0 {
          let w = r / (r + TAIL_KNEE);
          let scale = (1.0 + w * (r.powf(tail_alpha - 1.0) - 1.0)).min(TAIL_MAX_SCALE);
          for wet in &mut self.spec {
            *wet *= scale;
          }
        }
      }
    }
    // Real iFFT requires purely real DC and Nyquist bins; imaginary parts there only affected
    // the discarded imaginary time output of the complex iFFT.
    if let Some(dc) = self.spec.first_mut() {
      dc.im = 0.0;
    }
    if let Some(nyq) = self.spec.last_mut() {
      nyq.im = 0.0;
    }
    self
      .c2r
      .process_with_scratch(&mut self.spec, &mut self.time_buf, &mut self.scratch)
      .map_err(|e| format_err!("{e}"))?;
    // Remove the delayed `out_pre_gain` before overlap-add so each frame half is unscaled even
    // while `VoiceLeveler` ramps `pre_gain` over DPDFNet's 50 ms pipeline latency.
    let scale = 1.0 / (WIN as f32 * out_pre_gain);
    for ((o, &x), w) in self.overlap.iter_mut().zip(&self.time_buf).zip(&self.window) {
      *o += x * scale * w;
    }
    for (h, o) in hop.iter_mut().zip(&self.overlap) {
      *h = *o;
    }
    if !hop.iter().all(|h| h.is_finite()) {
      // A NaN would live on in the recurrent state forever: start the model over.
      self.state = tensor1(&self.init_state);
      self.overlap.fill(0.0);
      bail!("model produced non-finite output");
    }
    self.overlap.copy_within(HOP.., 0);
    for o in self.overlap.iter_mut().skip(WIN - HOP) {
      *o = 0.0;
    }
    Ok(())
  }
}

/// 100 Hz .. 4 kHz energy of one STFT frame (`TAIL_BAND_START..TAIL_BAND_START + TAIL_BAND_LEN`).
fn speech_band_energy(spec: &[Complex32]) -> f32 {
  spec.iter().skip(TAIL_BAND_START).take(TAIL_BAND_LEN).map(Complex32::norm_sqr).sum()
}

#[cfg(test)]
mod tests;

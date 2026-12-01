//! DPDFNet-2 48 kHz (Ceva-IP, Apache-2.0): DeepFilterNet2 with dual-path RNN blocks. Better on
//! soft speech under keyboard noise than DeepFilterNet 3, at ~3x its CPU (~11 % of a core).
//! Port of upstream's `dpdfnet.StreamEnhancer`: the ONNX graph takes one spectrum frame plus a
//! flat state vector (feature normalisation + RNN states); the Vorbis STFT (960 / 480) and the
//! overlap-add run here. Runs on tract 0.23, the same build as the DeepFilterNet 3 fork.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::io::Cursor;
use std::sync::Arc;

use crate::frame_fifo::{FrameInput, FrameOutput};

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx_23::prelude::*;
use tract_onnx_23::tract_core::internal::{
  AxisOp, EvalContext, EvalOp, LaneId, OpState, StaticName, bail, ensure, format_err,
};
use tract_onnx_23::tract_core::ops::array::Slice;
use tract_onnx_23::tract_core::ops::einsum::EinSum;
use tract_onnx_23::tract_core::ops::gru_seq::GruSeq;
use tract_onnx_23::tract_core::ops::konst::Const;
use tract_onnx_23::tract_core::ops::math::add;
use tract_onnx_23::tract_core::ops::scan::Scan;
use tract_onnx_23::tract_core::tract_linalg::element_wise::ElementWise;
use tract_onnx_23::tract_core::tract_linalg::routines::Func;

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
  output: FrameOutput,
  error_logged: bool,
}

impl DpdfEngine {
  /// Parses and optimises the embedded model (~120 ms).
  pub fn load() -> Result<Self, String> {
    Self::try_load(df::f16_weights::wanted()).map_err(|e| format!("{e:#}"))
  }

  /// Process samples in place; `atten_lim` = share of the dry signal mixed back in (None = full
  /// suppression). Output length == input length (whole 480-sample blocks add no FIFO lag; an
  /// unaligned block switches once to one primed hop).
  pub fn process(&mut self, samples: &mut [f32], atten_lim: Option<f32>) {
    self.output.begin_block(samples.len(), self.input.pending());
    self.input.push(samples);
    let mut hop = [0.0f32; HOP];
    while self.input.window().is_some() {
      let ok = match self.run_frame(&mut hop) {
        Ok(()) => true,
        Err(e) => {
          if !self.error_logged {
            log::error!("[Denoise] DPDFNet frame failed, passing audio through: {e:#}");
            self.error_logged = true;
          }
          false
        }
      };
      for (wet, x) in hop.iter().zip(self.input.window().unwrap_or_default().iter().take(HOP)) {
        self.dry.push_back(*x);
        let dry = self.dry.pop_front().unwrap_or(0.0);
        self.output.push(match (ok, atten_lim) {
          (false, _) => dry,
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

    let model = onnx
      .model_for_proto_model(&proto)?
      .with_input_fact(0, f32::fact([1, 1, BINS, 2]).into())?
      .with_input_fact(1, f32::fact([size]).into())?
      .into_typed()?
      .into_decluttered()?;
    let mut model = model;
    seed_grus_every_call(&mut model);
    Ok((model, init_state))
  }

  /// `f16`: store the matrix-vector weights as f16 (`df::f16_weights`).
  fn try_load(f16: bool) -> TractResult<Self> {
    let (mut model, init_state) = Self::load_decluttered()?;
    project_gru_seqs(&mut model)?;
    model = model.into_decluttered()?;
    if f16 {
      let saved = df::f16_weights::convert(&mut model)?;
      log::info!("[DPDFNet] weights as f16, {saved} bytes saved");
    }
    let mut opt = model.into_optimized()?;
    normalize_const_strides(&mut opt)?;
    replace_gru_seq_64(&mut opt)?;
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
      dry: VecDeque::new(),
      output: FrameOutput::new(HOP),
      error_logged: false,
    };
    engine.reset();
    Ok(engine)
  }

  /// One model step on the input's next window; writes the next HOP finished samples.
  fn run_frame(&mut self, hop: &mut [f32; HOP]) -> TractResult<()> {
    let input = self.input.window().unwrap_or_default();
    for ((dst, x), w) in self.time_buf.iter_mut().zip(input).zip(&self.window) {
      *dst = x * w;
    }
    self
      .r2c
      .process_with_scratch(&mut self.time_buf, &mut self.spec, &mut self.scratch)
      .map_err(|e| format_err!("{e}"))?;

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
    let scale = 1.0 / WIN as f32;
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

/// tract runs ONNX GRUs as streams: their hidden state stays in the session and `initial_h`
/// seeds only the first call. DPDFNet's four GRUs run across frequency inside one frame and
/// must start from `initial_h` on every call (the recurrent state over time is the model's own
/// `state` input); carried over, each frame started from the last one's top band and the model
/// cut the first ~150 ms of a word after a pause by 10-35 dB (`test_reset_matches_a_fresh_engine`).
fn seed_grus_every_call(model: &mut TypedModel) {
  for node in model.nodes.iter_mut() {
    if let Some(gru) = node.op_as::<GruSeq>() {
      node.op = Box::new(GruSeq { reset_every_turn: true, ..gru.clone() });
    } else if let Some(scan) = node.op_as::<Scan>() {
      node.op = Box::new(Scan { reset_every_turn: true, ..scan.clone() });
    }
  }
}

/// Moves `GruSeq`'s input-side product (`X * W^T + Wb`) out into `EinSum` + `Add` even at
/// `hidden == 64` (tract 0.23.11's `GruSeq::declutter` skips `hidden <= 64`, leaving `X * W^T` on
/// ndarray's unpacked `.dot()`). Mirrors `GruSeq::declutter` verbatim so the result is lossless.
fn project_gru_seqs(model: &mut TypedModel) -> TractResult<()> {
  let ids: Vec<usize> =
    model.nodes().iter().filter_map(|n| n.op_as::<GruSeq>().filter(|g| !g.projected).map(|_| n.id)).collect();
  for id in ids {
    let node = model.node(id);
    let Some(gru) = node.op_as::<GruSeq>().cloned() else { continue };
    let h = gru.hidden;
    let mut patch = TypedModelPatch::default();
    let taps = patch.taps(model, &node.inputs)?;
    let (Some(&x_tap), Some(&w_tap)) = (taps.first(), taps.get(1)) else { continue };
    let name = &node.name;
    let xw_outs = patch.wire_node(
      format!("{name}.xw"),
      EinSum { axes: "btk,gk->btg".parse()?, operating_dt: f32::datum_type(), q_params: None },
      &[x_tap, w_tap],
    )?;
    let Some(&mut_xw) = xw_outs.first() else { continue };
    let mut xw = mut_xw;
    if gru.has_bias
      && let Some(&b_tap) = taps.get(3)
    {
      let b_rank = patch.outlet_fact(b_tap)?.rank();
      if b_rank >= 1 {
        let wb_outs = patch.wire_node(format!("{name}.wb"), Slice::new(b_rank - 1, 0, 3 * h), &[b_tap])?;
        if let Some(&mut_wb) = wb_outs.first() {
          let mut wb = mut_wb;
          for axis in 0..3usize.saturating_sub(b_rank) {
            let added = patch.wire_node(format!("{name}.wb.add_axis{axis}"), AxisOp::Add(0), &[wb])?;
            if let Some(&o) = added.first() {
              wb = o;
            }
          }
          let sum = patch.wire_node(format!("{name}.xw_b"), add(), &[xw, wb])?;
          if let Some(&o) = sum.first() {
            xw = o;
          }
        }
      }
    }
    let mut inputs = tvec!(xw);
    inputs.extend(taps.iter().skip(2).copied());
    let outputs = patch.wire_node(name, GruSeq { projected: true, ..gru }, &inputs)?;
    for (ix, o) in outputs.iter().enumerate() {
      patch.shunt_outside(model, OutletId::new(id, ix), *o)?;
    }
    patch.apply(model)?;
  }
  Ok(())
}

/// Rebuilds `f32` `Const` tensors whose strides differ from `natural_strides(shape)` (e.g.
/// `[1, 64]` with strides `[1, 1]` instead of `[64, 1]`). In tract 0.23.11, `OptBinChain::eval`
/// checks `strides == natural_strides` and falls back to generic ndarray broadcast otherwise
/// (~40 us/frame across the 4 `ln_inter` LayerNorm affine layers).
fn normalize_const_strides(model: &mut TypedModel) -> TractResult<()> {
  for id in 0..model.nodes.len() {
    let Some(konst) = model.node(id).op_as::<Const>() else { continue };
    let val = konst.val();
    if val.datum_type() != f32::datum_type() || !val.is_plain_ram() {
      continue;
    }
    let nat = Tensor::natural_strides(val.shape());
    if val.strides() == &*nat {
      continue;
    }
    let rebuilt = Tensor::from_shape(val.shape(), val.try_as_plain_ram()?.as_slice::<f32>()?)?;
    model.node_mut(id).op = Box::new(Const::new(rebuilt.into_arc_tensor())?);
  }
  Ok(())
}

/// Replaces projected `hidden == 64, batch == 1` `GruSeq` nodes with `FastGruSeq64`: avoids
/// tract 0.23.11's per-step packing/dispatch overhead, per-call heap allocations, and the AMD
/// AVX-512 `128x1` 33 % tile-padding waste on `m = 192`.
fn replace_gru_seq_64(model: &mut TypedModel) -> TractResult<()> {
  let no_avx512 = std::env::var("TRACT_CPU_ISA").is_ok_and(|v| v.contains("-avx512f"));
  #[cfg(target_arch = "x86_64")]
  let use_avx512 = !no_avx512 && is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("fma");
  #[cfg(target_arch = "x86_64")]
  let use_avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
  #[cfg(not(target_arch = "x86_64"))]
  let (use_avx512, use_avx2) = (false, false);

  let sigmoid: Arc<dyn ElementWise<f32>> = Arc::from(Func::Sigmoid.ew_f32()?);
  let tanh: Arc<dyn ElementWise<f32>> = Arc::from(Func::Tanh.ew_f32()?);

  for id in 0..model.nodes.len() {
    let Some(gru) = model.node(id).op_as::<GruSeq>().cloned() else { continue };
    if !gru.projected || gru.hidden != 64 {
      continue;
    }
    let inputs = model.node(id).inputs.clone();
    let (Some(&x_in), Some(&r_in)) = (inputs.first(), inputs.get(1)) else { continue };
    if model.outlet_fact(x_in)?.shape.first() != Some(&1.to_dim()) {
      continue;
    }
    let Some(r) = model.outlet_fact(r_in)?.konst.clone() else { continue };
    let r_slice = r.try_as_plain_ram()?.as_slice::<f32>()?;
    if r_slice.len() != 192 * 64 {
      continue;
    }
    // Store R transposed and split into 3 gate blocks `[3][64][64]`, so each 64-wide gate
    // accumulator fits in 4 ZMM (AVX-512) or 8 YMM (AVX2) registers with zero spilling.
    let mut r_blocks = vec![[[0.0f32; 64]; 64]; 3];
    for (g, block) in r_blocks.iter_mut().enumerate() {
      for (m_in_g, row_src) in r_slice.as_chunks::<64>().0.iter().skip(g * 64).take(64).enumerate() {
        for (dst_k, &w) in block.iter_mut().zip(row_src.iter()) {
          if let Some(slot) = dst_k.get_mut(m_in_g) {
            *slot = w;
          }
        }
      }
    }
    let Ok(r_blocks): Result<Box<[[[f32; 64]; 64]; 3]>, _> = r_blocks.into_boxed_slice().try_into() else {
      continue;
    };
    let mut rb = [[0.0f32; 64]; 3];
    if gru.has_bias {
      let Some(&b_in) = inputs.get(2) else { continue };
      let Some(b) = model.outlet_fact(b_in)?.konst.clone() else { continue };
      let b_slice = b.try_as_plain_ram()?.as_slice::<f32>()?;
      if b_slice.len() < 384 {
        continue;
      }
      for (dst, src) in rb.iter_mut().zip(b_slice.as_chunks::<64>().0.iter().skip(3)) {
        dst.copy_from_slice(src);
      }
    }
    model.node_mut(id).op = Box::new(FastGruSeq64 {
      r_blocks: Arc::from(r_blocks),
      rb,
      chunk: gru.chunk,
      emit_y: gru.emit_y,
      reset_every_turn: gru.reset_every_turn,
      use_avx512,
      use_avx2,
      sigmoid: Arc::clone(&sigmoid),
      tanh: Arc::clone(&tanh),
    });
  }
  Ok(())
}

#[derive(Clone)]
struct FastGruSeq64 {
  r_blocks: Arc<[[[f32; 64]; 64]; 3]>,
  rb: [[f32; 64]; 3],
  chunk: isize,
  emit_y: bool,
  reset_every_turn: bool,
  use_avx512: bool,
  use_avx2: bool,
  sigmoid: Arc<dyn ElementWise<f32>>,
  tanh: Arc<dyn ElementWise<f32>>,
}

impl std::fmt::Debug for FastGruSeq64 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FastGruSeq64")
      .field("chunk", &self.chunk)
      .field("emit_y", &self.emit_y)
      .field("reset_every_turn", &self.reset_every_turn)
      .finish()
  }
}

impl PartialEq for FastGruSeq64 {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.r_blocks, &other.r_blocks)
      && self.chunk == other.chunk
      && self.emit_y == other.emit_y
      && self.reset_every_turn == other.reset_every_turn
  }
}
impl Eq for FastGruSeq64 {}

impl std::hash::Hash for FastGruSeq64 {
  fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
    Arc::as_ptr(&self.r_blocks).hash(state);
    self.chunk.hash(state);
    self.emit_y.hash(state);
    self.reset_every_turn.hash(state);
  }
}

#[derive(Clone, Debug, Default)]
struct FastGruSeq64State {
  h: Option<[f32; 64]>,
}

#[inline(always)]
fn matvec_64x64_add_scalar(r_t: &[[f32; 64]; 64], h: &[f32; 64], out: &mut [f32; 64]) {
  let mut acc = *out;
  for (row, &hk) in r_t.iter().zip(h.iter()) {
    for (o, &w) in acc.iter_mut().zip(row.iter()) {
      *o += hk * w;
    }
  }
  *out = acc;
}

/// `out[g] += r_blocks[g]^T * h` for the 3 gates using 4 ZMM accumulators per gate (zero spills,
/// single sequential weight stream per gate to avoid 16 KB aliasing across gates).
///
/// # Safety
///
/// The CPU must support `avx512f` and `fma` (checked with `is_x86_feature_detected!` in `replace_gru_seq_64`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,fma")]
unsafe fn matvec_3x64x64_avx512(r_blocks: &[[[f32; 64]; 64]; 3], h: &[f32; 64], out: &mut [[f32; 64]; 3]) {
  use std::arch::x86_64::{_mm512_fmadd_ps, _mm512_loadu_ps, _mm512_set1_ps, _mm512_storeu_ps};

  for (block, acc) in r_blocks.iter().zip(out.iter_mut()) {
    // SAFETY: `acc` is `[f32; 64]`, so 4 unaligned 16-float loads at 0, 16, 32, 48 are in bounds.
    let (mut a0, mut a1, mut a2, mut a3) = unsafe {
      let p = acc.as_ptr();
      (_mm512_loadu_ps(p), _mm512_loadu_ps(p.add(16)), _mm512_loadu_ps(p.add(32)), _mm512_loadu_ps(p.add(48)))
    };
    for (row, &hk) in block.iter().zip(h.iter()) {
      let vh = _mm512_set1_ps(hk);
      // SAFETY: `row` is `[f32; 64]`, so 4 unaligned 16-float loads at 0, 16, 32, 48 are in bounds.
      unsafe {
        let w = row.as_ptr();
        a0 = _mm512_fmadd_ps(vh, _mm512_loadu_ps(w), a0);
        a1 = _mm512_fmadd_ps(vh, _mm512_loadu_ps(w.add(16)), a1);
        a2 = _mm512_fmadd_ps(vh, _mm512_loadu_ps(w.add(32)), a2);
        a3 = _mm512_fmadd_ps(vh, _mm512_loadu_ps(w.add(48)), a3);
      }
    }
    // SAFETY: `acc` is `[f32; 64]`, so 4 unaligned 16-float stores at 0, 16, 32, 48 are in bounds.
    unsafe {
      let p = acc.as_mut_ptr();
      _mm512_storeu_ps(p, a0);
      _mm512_storeu_ps(p.add(16), a1);
      _mm512_storeu_ps(p.add(32), a2);
      _mm512_storeu_ps(p.add(48), a3);
    }
  }
}

/// `out[g] += r_blocks[g]^T * h` for the 3 gates using 8 YMM accumulators per gate (zero spills).
///
/// # Safety
///
/// The CPU must support `avx2` and `fma` (checked with `is_x86_feature_detected!` in `replace_gru_seq_64`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn matvec_3x64x64_avx2(r_blocks: &[[[f32; 64]; 64]; 3], h: &[f32; 64], out: &mut [[f32; 64]; 3]) {
  use std::arch::x86_64::{_mm256_fmadd_ps, _mm256_loadu_ps, _mm256_set1_ps, _mm256_storeu_ps};

  for (block, acc) in r_blocks.iter().zip(out.iter_mut()) {
    // SAFETY: `acc` is `[f32; 64]`, so 8 unaligned 8-float loads at 0..56 are in bounds.
    let (mut a0, mut a1, mut a2, mut a3, mut a4, mut a5, mut a6, mut a7) = unsafe {
      let p = acc.as_ptr();
      (
        _mm256_loadu_ps(p),
        _mm256_loadu_ps(p.add(8)),
        _mm256_loadu_ps(p.add(16)),
        _mm256_loadu_ps(p.add(24)),
        _mm256_loadu_ps(p.add(32)),
        _mm256_loadu_ps(p.add(40)),
        _mm256_loadu_ps(p.add(48)),
        _mm256_loadu_ps(p.add(56)),
      )
    };
    for (row, &hk) in block.iter().zip(h.iter()) {
      let vh = _mm256_set1_ps(hk);
      // SAFETY: `row` is `[f32; 64]`, so 8 unaligned 8-float loads at 0..56 are in bounds.
      unsafe {
        let w = row.as_ptr();
        a0 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w), a0);
        a1 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(8)), a1);
        a2 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(16)), a2);
        a3 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(24)), a3);
        a4 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(32)), a4);
        a5 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(40)), a5);
        a6 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(48)), a6);
        a7 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w.add(56)), a7);
      }
    }
    // SAFETY: `acc` is `[f32; 64]`, so 8 unaligned 8-float stores at 0..56 are in bounds.
    unsafe {
      let p = acc.as_mut_ptr();
      _mm256_storeu_ps(p, a0);
      _mm256_storeu_ps(p.add(8), a1);
      _mm256_storeu_ps(p.add(16), a2);
      _mm256_storeu_ps(p.add(24), a3);
      _mm256_storeu_ps(p.add(32), a4);
      _mm256_storeu_ps(p.add(40), a5);
      _mm256_storeu_ps(p.add(48), a6);
      _mm256_storeu_ps(p.add(56), a7);
    }
  }
}

impl Op for FastGruSeq64 {
  fn name(&self) -> StaticName {
    "FastGruSeq64".into()
  }
  tract_onnx_23::tract_core::op_as_typed_op!();
}

impl EvalOp for FastGruSeq64 {
  tract_onnx_23::tract_core::not_out_of_plan!();
  fn state(&self, _ctx: &EvalContext) -> TractResult<Option<Box<dyn OpState>>> {
    Ok(Some(Box::<FastGruSeq64State>::default()))
  }
}

impl OpState for FastGruSeq64State {
  fn eval(&mut self, _ctx: &EvalContext, op: &dyn Op, inputs: TVec<TValue>) -> TractResult<TVec<TValue>> {
    let op = op.downcast_ref::<FastGruSeq64>().ok_or_else(|| format_err!("wrong op"))?;
    let xw_in = inputs.first().ok_or_else(|| format_err!("FastGruSeq64 missing xw"))?;
    let t_len = *xw_in.shape().get(1).ok_or_else(|| format_err!("FastGruSeq64 xw rank < 2"))?;
    let xw = xw_in.try_as_plain_ram()?.as_slice::<f32>()?;
    ensure!(xw.len() == t_len * 192, "FastGruSeq64 xw len {} != {} * 192", xw.len(), t_len);

    let mut ht = match self.h.filter(|_| !op.reset_every_turn) {
      Some(c) => c,
      None => {
        let h0_in = inputs.last().ok_or_else(|| format_err!("FastGruSeq64 missing h0"))?;
        let h0 = h0_in.try_as_plain_ram()?.as_slice::<f32>()?;
        let Some(h0_64) = h0.get(..64) else {
          bail!("FastGruSeq64 h0 len {} < 64", h0.len());
        };
        let mut arr = [0.0f32; 64];
        arr.copy_from_slice(h0_64);
        arr
      }
    };

    let y_len = if op.emit_y { t_len } else { 0 };
    let mut y = Tensor::zero::<f32>(&[1, y_len, 64])?;
    {
      let mut y_ram = y.try_as_plain_ram_mut()?;
      let y_slice = y_ram.as_slice_mut::<f32>()?;

      for step in 0..t_len {
        let t = if op.chunk < 0 { t_len - 1 - step } else { step };
        let mut rh = op.rb;
        #[cfg(target_arch = "x86_64")]
        if op.use_avx512 {
          // SAFETY: `use_avx512` is set only when `avx512f` and `fma` are detected.
          unsafe { matvec_3x64x64_avx512(&op.r_blocks, &ht, &mut rh) };
        } else if op.use_avx2 {
          // SAFETY: `use_avx2` is set only when `avx2` and `fma` are detected.
          unsafe { matvec_3x64x64_avx2(&op.r_blocks, &ht, &mut rh) };
        } else {
          for (block, acc) in op.r_blocks.iter().zip(rh.iter_mut()) {
            matvec_64x64_add_scalar(block, &ht, acc);
          }
        }
        #[cfg(not(target_arch = "x86_64"))]
        for (block, acc) in op.r_blocks.iter().zip(rh.iter_mut()) {
          matvec_64x64_add_scalar(block, &ht, acc);
        }

        let Some(xw_t) = xw.get(t * 192..(t + 1) * 192) else {
          bail!("FastGruSeq64 xw step {t} out of bounds");
        };
        let (xw_z, rest) = xw_t.split_at(64);
        let (xw_r, xw_n) = rest.split_at(64);
        let [rh_z, rh_r, rh_n] = &rh;

        let mut zr = [0.0f32; 128];
        let (z_gate, r_gate) = zr.split_at_mut(64);
        for ((o, &x), &r) in z_gate.iter_mut().zip(xw_z).zip(rh_z) {
          *o = x + r;
        }
        for ((o, &x), &r) in r_gate.iter_mut().zip(xw_r).zip(rh_r) {
          *o = x + r;
        }
        op.sigmoid.run(&mut zr)?;
        let (z_gate, r_gate) = zr.split_at(64);

        let mut n = [0.0f32; 64];
        for (((o, &x), &rg), &rn) in n.iter_mut().zip(xw_n).zip(r_gate).zip(rh_n) {
          *o = x + rg * rn;
        }
        op.tanh.run(&mut n)?;

        for ((h, &cand), &zg) in ht.iter_mut().zip(&n).zip(z_gate) {
          *h = cand + zg * (*h - cand);
        }
        if op.emit_y
          && let Some(dst) = y_slice.get_mut(t * 64..(t + 1) * 64)
        {
          dst.copy_from_slice(&ht);
        }
      }
    }

    self.h = if op.reset_every_turn { None } else { Some(ht) };
    let h_out = Tensor::from_shape(&[1, 1, 64], &ht)?;
    Ok(tvec!(y.into(), h_out.into()))
  }

  fn reset_lanes(&mut self, _lanes: &[LaneId]) -> TractResult<()> {
    bail!("FastGruSeq64 is not lane-aware: it carries a single hidden state")
  }
}

impl TypedOp for FastGruSeq64 {
  fn output_facts(&self, inputs: &[&TypedFact]) -> TractResult<TVec<TypedFact>> {
    let x = inputs.first().ok_or_else(|| format_err!("FastGruSeq64 missing input 0"))?;
    let batch = x.shape.first().ok_or_else(|| format_err!("FastGruSeq64 x rank < 1"))?.clone();
    let t = x.shape.get(1).ok_or_else(|| format_err!("FastGruSeq64 x rank < 2"))?.clone();
    let y_len = if self.emit_y { t } else { 0.to_dim() };
    Ok(tvec!(f32::fact([batch.clone(), y_len, 64.to_dim()]), f32::fact([batch, 1.to_dim(), 64.to_dim()])))
  }
  tract_onnx_23::tract_core::as_op!();
}

#[cfg(test)]
mod tests {
  use super::*;

  /// f16 weights reach the model and keep its output close to f32 (measured 55 dB below the
  /// signal; a bit-identical output would mean the conversion did nothing).
  #[test]
  fn test_f16_weights_stay_close_to_f32() {
    let mut reader =
      hound::WavReader::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/denoise/speech_clean.wav")).unwrap();
    let speech: Vec<f32> = reader.samples::<i16>().take(3 * 48_000).map(|s| s.unwrap() as f32 / 32768.0).collect();
    let run = |f16: bool| {
      let mut engine = DpdfEngine::try_load(f16).unwrap();
      let mut x = speech.clone();
      for block in x.chunks_mut(HOP) {
        engine.process(block, None);
      }
      x
    };
    let (f32_out, f16_out) = (run(false), run(true));
    let signal: f32 = f32_out.iter().map(|x| x * x).sum();
    let diff: f32 = f32_out.iter().zip(&f16_out).map(|(a, b)| (a - b) * (a - b)).sum();
    assert!(diff > 0.0, "f16 output is bit-identical: weights were not converted");
    let below_db = 10.0 * (signal / diff).log10();
    assert!(below_db > 30.0, "f16 output only {below_db:.1} dB below the signal");
  }

  /// A cold reset leaves nothing of the audio before: the output equals a fresh engine's, bit
  /// for bit. Fails while tract carries a GRU's hidden state across calls (`seed_grus_every_call`).
  #[test]
  fn test_reset_matches_a_fresh_engine() {
    let mut reader =
      hound::WavReader::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/denoise/speech_clean.wav")).unwrap();
    let speech: Vec<f32> = reader.samples::<i16>().take(2 * 48_000).map(|s| s.unwrap() as f32 / 32768.0).collect();
    let (before, after) = speech.split_at(48_000);
    let run = |engine: &mut DpdfEngine, audio: &[f32]| {
      let mut x = audio.to_vec();
      x.chunks_mut(HOP).for_each(|b| engine.process(b, None));
      x
    };
    let mut used = DpdfEngine::try_load(false).unwrap();
    run(&mut used, before);
    used.reset();
    let mut fresh = DpdfEngine::try_load(false).unwrap();
    assert_eq!(run(&mut used, after), run(&mut fresh, after));
  }

  /// Graph optimizations (`project_gru_seqs`, `normalize_const_strides`, `FastGruSeq64`) stay
  /// mathematically lossless against stock tract 0.23.11 (FMA rounding only, > 80 dB below signal).
  #[test]
  fn test_graph_opts_stay_close_to_stock_tract() {
    let mut reader =
      hound::WavReader::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/denoise/speech_clean.wav")).unwrap();
    let speech: Vec<f32> = reader.samples::<i16>().take(3 * 48_000).map(|s| s.unwrap() as f32 / 32768.0).collect();

    let (mut stock_model, init_state) = DpdfEngine::load_decluttered().unwrap();
    df::f16_weights::convert(&mut stock_model).unwrap();
    let stock_plan = stock_model.into_optimized().unwrap().into_runnable().unwrap();

    let mut opt_engine = DpdfEngine::try_load(true).unwrap();
    let mut stock_engine = DpdfEngine::try_load(true).unwrap();
    stock_engine.runner = stock_plan.spawn().unwrap();
    stock_engine.init_state = init_state;
    stock_engine.reset();

    let (mut stock_out, mut opt_out) = (speech.clone(), speech);
    for (a, b) in stock_out.chunks_mut(HOP).zip(opt_out.chunks_mut(HOP)) {
      stock_engine.process(a, None);
      opt_engine.process(b, None);
    }
    let signal: f32 = stock_out.iter().map(|x| x * x).sum();
    let diff: f32 = stock_out.iter().zip(&opt_out).map(|(a, b)| (a - b) * (a - b)).sum();
    let below_db = if diff > 0.0 { 10.0 * (signal / diff).log10() } else { f32::INFINITY };
    assert!(below_db > 80.0, "graph opts diverged from stock tract: only {below_db:.1} dB below signal");
  }

  /// Op-level CPU profiler for `dpdfnet2_48khz_hr.onnx` (stock vs optimized, f32 vs f16 weights),
  /// modeled after `deep_filter::tract::tests::f16_weights_op_profile_report`.
  /// Run: `cargo test -p gamersequalizer-mic-chain --release op_profile_report -- --ignored --nocapture`
  /// Without AVX-512: `$env:TRACT_CPU_ISA='-avx512f'; ...`
  #[test]
  #[ignore]
  fn op_profile_report() {
    use std::collections::{BTreeMap, HashMap};
    use std::time::Instant;
    use tract_onnx_23::tract_core::plan;

    let iters: usize = std::env::var("PROF_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    let warmup: usize = 40;
    let rounds: usize = 5;

    let (decluttered, init_state) = DpdfEngine::load_decluttered().unwrap();
    let build_state = |f16: bool, optimised: bool| -> TypedSimpleState {
      let mut m = decluttered.clone();
      if optimised {
        project_gru_seqs(&mut m).unwrap();
        m = m.into_decluttered().unwrap();
      }
      if f16 {
        df::f16_weights::convert(&mut m).unwrap();
      }
      let mut opt = m.into_optimized().unwrap();
      if optimised {
        normalize_const_strides(&mut opt).unwrap();
        replace_gru_seq_64(&mut opt).unwrap();
      }
      opt.into_runnable().unwrap().spawn().unwrap()
    };

    let op_key = |model: &TypedModel, node: &TypedNode| -> String {
      let name = node.op().name().to_string();
      let info = node.op().info().unwrap_or_default().join(" ");
      if name == "OptMatMul" {
        let mult = info.split("Mult: ").nth(1).and_then(|s| s.split(" with ").next()).unwrap_or("");
        let kernel = info.split('[').nth(1).and_then(|s| s.split(']').next()).unwrap_or("");
        let packed = if info.contains("PackedF16") { "f16" } else { "f32" };
        return format!("{name} {mult} {kernel} {packed}");
      }
      if name.contains("Gru") || name.contains("Scan") || name.contains("Conv") || name.contains("EinSum") {
        let in_shapes: Vec<String> = node
          .inputs
          .iter()
          .take(3)
          .filter_map(|i| model.outlet_fact(*i).ok().map(|f| format!("{:?}", f.shape)))
          .collect();
        let out_shape = model.outlet_fact(OutletId::new(node.id, 0)).ok().map(|f| format!("{:?}", f.shape));
        let extra = node
          .op_as::<tract_onnx_23::tract_core::ops::gru_seq::GruSeq>()
          .and_then(|g| g.packed_r.as_ref().map(|(m, _, _)| format!(" R_kern={}", m.name())))
          .unwrap_or_default();
        return format!(
          "{name} in=[{}] out={} | {}{extra}",
          in_shapes.join(", "),
          out_shape.unwrap_or_default(),
          info.chars().take(90).collect::<String>()
        );
      }
      if name.starts_with("OptBinChain") {
        let out_shape = model.outlet_fact(OutletId::new(node.id, 0)).ok().map(|f| format!("{:?}", f.shape));
        return format!("{name} out={}", out_shape.unwrap_or_default());
      }
      name
    };

    let names = ["stock f32", "stock f16", "opt f32", "opt f16"];
    let mut states =
      [build_state(false, false), build_state(true, false), build_state(false, true), build_state(true, true)];

    // Real speech spectra from speech_clean.wav (digital zeros are ~50-100 us slower in DPDFNet).
    let mut reader =
      hound::WavReader::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/denoise/speech_clean.wav")).unwrap();
    let speech: Vec<f32> = reader.samples::<i16>().take(2 * 48_000).map(|s| s.unwrap() as f32 / 32768.0).collect();
    let mut planner = RealFftPlanner::<f32>::new();
    let r2c = planner.plan_fft_forward(WIN);
    let mut scratch = vec![Complex32::default(); r2c.get_scratch_len()];
    let window: Vec<f32> = (0..WIN)
      .map(|i| {
        let s = (0.5 * PI * (i as f32 + 0.5) / (WIN as f32 / 2.0)).sin();
        (0.5 * PI * s * s).sin()
      })
      .collect();
    let mut time_buf = vec![0.0f32; WIN];
    let mut spec = vec![Complex32::default(); BINS];
    let mut frames: Vec<TValue> = Vec::new();
    let mut offset = 0;
    while offset + WIN <= speech.len() {
      for ((dst, &x), &w) in time_buf.iter_mut().zip(&speech[offset..offset + WIN]).zip(&window) {
        *dst = x * w;
      }
      r2c.process_with_scratch(&mut time_buf, &mut spec, &mut scratch).unwrap();
      let mut t = Tensor::zero::<f32>(&[1, 1, BINS, 2]).unwrap();
      for ([re, im], c) in
        t.try_as_plain_ram_mut().unwrap().as_slice_mut::<f32>().unwrap().as_chunks_mut::<2>().0.iter_mut().zip(&spec)
      {
        *re = c.re;
        *im = c.im;
      }
      frames.push(t.into());
      offset += HOP;
    }
    let state_init: TValue = tensor1(&init_state).into();

    // Settle boost clock before timed rounds.
    let mut settle_state = state_init.clone();
    for i in 0..100 {
      let out = states[0].run(tvec![frames[i % frames.len()].clone(), settle_state]).unwrap();
      settle_state = out[1].clone();
      std::hint::black_box(&out[0]);
    }

    // Raw runner.run (median across rounds, interleaved; recurrent state threaded per round).
    let mut raw_rounds = vec![Vec::with_capacity(rounds); states.len()];
    for _ in 0..rounds {
      for (w, st) in states.iter_mut().enumerate() {
        let mut round_s = 0.0f64;
        let mut cur_state = state_init.clone();
        for i in 0..iters + warmup {
          let spec_in = frames[i % frames.len()].clone();
          let t0 = Instant::now();
          let out = st.run(tvec![spec_in, cur_state]).unwrap();
          if i >= warmup {
            round_s += t0.elapsed().as_secs_f64();
          }
          let mut out_it = out.into_iter();
          std::hint::black_box(out_it.next());
          cur_state = out_it.next().unwrap();
        }
        raw_rounds[w].push(round_s);
      }
    }

    // Per-op profile for opt f16 (and stock f16) over 2 rounds.
    let prof_rounds = 2usize;
    let mut by_op = [(); 4].map(|_| BTreeMap::<String, (f64, usize)>::new());
    let mut prof_total = [0.0f64; 4];
    for _round in 0..prof_rounds {
      for w in [1usize, 3usize] {
        let st = &mut states[w];
        let mut keys = HashMap::<usize, String>::new();
        let mut counts = HashMap::<String, usize>::new();
        for node in st.model().nodes() {
          let k = op_key(st.model(), node);
          *counts.entry(k.clone()).or_default() += 1;
          keys.insert(node.id, k);
        }
        let mut cur_state = state_init.clone();
        for i in 0..iters + warmup {
          let spec_in = frames[i % frames.len()].clone();
          let t0 = Instant::now();
          let out = st
            .run_plan_with_eval(tvec![spec_in, cur_state], |ctx, s, node, input| {
              let t = Instant::now();
              let r = plan::eval(ctx, s, node, input);
              if i >= warmup {
                let k = &keys[&node.id];
                let entry = by_op[w].entry(k.clone()).or_insert((0.0, counts[k]));
                entry.0 += t.elapsed().as_secs_f64();
              }
              r
            })
            .unwrap();
          if i >= warmup {
            prof_total[w] += t0.elapsed().as_secs_f64();
          }
          let mut out_it = out.into_iter();
          std::hint::black_box(out_it.next());
          cur_state = out_it.next().unwrap();
        }
      }
    }

    let isa = std::env::var("TRACT_CPU_ISA").unwrap_or_else(|_| "default".into());
    eprintln!("\n=== DPDFNet op profile (TRACT_CPU_ISA={isa}, median of {rounds}x{iters} frames) ===");
    for (w, name) in names.iter().enumerate() {
      raw_rounds[w].sort_by(|a, b| a.partial_cmp(b).unwrap());
      let raw_us = raw_rounds[w][rounds / 2] / iters as f64 * 1e6;
      eprintln!(
        "  {name:<12}: raw={raw_us:>6.1} us/frame ({:>5.2} % core) | nodes={}",
        raw_us / 100.0,
        states[w].model().nodes().len()
      );
    }
    for w in [1usize, 3usize] {
      let us = |s: f64| s / (prof_rounds * iters) as f64 * 1e6;
      let ops_sum: f64 = by_op[w].values().map(|(s, _)| *s).sum();
      eprintln!(
        "\n--- {} op breakdown (profiled={:.1} us, ops_sum={:.1} us) ---",
        names[w],
        us(prof_total[w]),
        us(ops_sum)
      );
      let mut rows: Vec<_> = by_op[w].iter().collect();
      rows.sort_by(|a, b| b.1.0.partial_cmp(&a.1.0).unwrap());
      for (op, (s, cnt)) in rows.iter().take(25) {
        let op_us = us(*s);
        let pct = op_us / us(ops_sum) * 100.0;
        eprintln!("  [{cnt:>3}x] {op:<95} {:>7.1} us ({:>5.1}%)", op_us, pct);
      }
    }
  }
}

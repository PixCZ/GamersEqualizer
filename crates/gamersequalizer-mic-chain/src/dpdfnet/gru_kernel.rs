//! Tract graph optimizations and custom SIMD `FastGruSeq64` op for DPDFNet-2.
//!
//! Keeps all `unsafe` x86_64 AVX-512 / AVX2 intrinsics isolated from `DpdfEngine`'s STFT pipeline.

use std::sync::Arc;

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

#[derive(Clone, Debug, Default)]
struct FastGruSeq64State {
  h: Option<[f32; 64]>,
}

/// tract runs ONNX GRUs as streams: their hidden state stays in the session and `initial_h`
/// seeds only the first call. DPDFNet's four GRUs run across frequency inside one frame and
/// must start from `initial_h` on every call (the recurrent state over time is the model's own
/// `state` input); carried over, each frame started from the last one's top band and the model
/// cut the first ~150 ms of a word after a pause by 10-35 dB (`test_reset_matches_a_fresh_engine`).
pub(super) fn seed_grus_every_call(model: &mut TypedModel) {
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
pub(super) fn project_gru_seqs(model: &mut TypedModel) -> TractResult<()> {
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
pub(super) fn normalize_const_strides(model: &mut TypedModel) -> TractResult<()> {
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
pub(super) fn replace_gru_seq_64(model: &mut TypedModel) -> TractResult<()> {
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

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

/// Non-finite input (`Inf` / `NaN`) never poisons `dry_band_energy` or triggers a spurious
/// `TAIL_MAX_SCALE` boost on subsequent valid frames.
#[test]
fn test_non_finite_input_does_not_poison_tail_recovery() {
  let mut engine = DpdfEngine::try_load(true).unwrap();
  let mut bad = [0.0f32; HOP];
  bad[0] = f32::INFINITY;
  bad[1] = f32::NAN;
  engine.process_with(&mut bad, Some(0.005), 1.0, 0.70);
  // 8 clean quiet sine blocks after the glitch: every output sample must be finite and stay bounded.
  let mut peak = 0.0f32;
  for block_idx in 0..8 {
    let mut blk = [0.0f32; HOP];
    for (i, s) in blk.iter_mut().enumerate() {
      let t = (block_idx * HOP + i) as f32 / 48_000.0;
      *s = 0.05 * (2.0 * PI * 440.0 * t).sin();
    }
    engine.process_with(&mut blk, Some(0.005), 1.0, 0.70);
    if block_idx > LOOKAHEAD_HOPS {
      for &s in &blk {
        assert!(s.is_finite(), "non-finite output after recovery");
        peak = peak.max(s.abs());
      }
    }
  }
  assert!(peak < 0.2, "spurious boost after Inf input: peak {peak}");
}

/// Stepping `pre_gain` mid-stream (+12 dB) must not dip the buffered 40 ms of speech already
/// inside DPDFNet's lookahead pipeline (removing the delayed `out_pre_gain` before OLA keeps wet
/// and dry aligned to the frame that entered 4 hops earlier).
#[test]
fn test_pre_gain_step_does_not_dip_output() {
  let mut reader =
    hound::WavReader::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test_data/denoise/speech_clean.wav")).unwrap();
  let speech: Vec<f32> = reader.samples::<i16>().take(2 * 48_000).map(|s| s.unwrap() as f32 / 32768.0 * 0.1).collect();

  let run = |step_at: Option<usize>| {
    let mut engine = DpdfEngine::try_load(true).unwrap();
    let mut out = speech.clone();
    for (idx, block) in out.chunks_mut(HOP).enumerate() {
      let pg = if step_at.is_some_and(|s| idx >= s) { 4.0 } else { 1.0 };
      engine.process_with(block, Some(0.005), pg, 0.70);
    }
    out
  };
  let step_block = 80; // 0.80 s, inside active speech
  let steady = run(None);
  let stepped = run(Some(step_block));
  let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt();
  // During the 4 lookahead hops right after the step, the output comes from pre-step frames:
  // without delayed pre-gain removal those 4 hops dipped by -12 dB (4x).
  for b in step_block..step_block + LOOKAHEAD_HOPS {
    let r = b * HOP..(b + 1) * HOP;
    let ref_rms = rms(&steady[r.clone()]);
    if ref_rms > 1e-4 {
      let diff_db = 20.0 * (rms(&stepped[r]) / ref_rms).log10();
      assert!(diff_db.abs() < 2.0, "block {b}: output drifted {diff_db:+.1} dB during pre_gain step");
    }
  }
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
      gru_kernel::project_gru_seqs(&mut m).unwrap();
      m = m.into_decluttered().unwrap();
    }
    if f16 {
      df::f16_weights::convert(&mut m).unwrap();
    }
    let mut opt = m.into_optimized().unwrap();
    if optimised {
      gru_kernel::normalize_const_strides(&mut opt).unwrap();
      gru_kernel::replace_gru_seq_64(&mut opt).unwrap();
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

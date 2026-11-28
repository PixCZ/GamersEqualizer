//! Runtime-dispatched f32 dot product: AVX2 + FMA on x86_64 when supported, otherwise an
//! 8-way unrolled scalar fallback. Covers STFT, all 4 Conv1d layers, the LSTM and the 48 kHz
//! decimator (~100 % of Silero VAD's multiply-adds).

#![allow(unsafe_code, reason = "AVX2+FMA intrinsics require unsafe for raw-pointer loads and target_feature calls")]

#[inline]
pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
  #[cfg(target_arch = "x86_64")]
  {
    if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
      // SAFETY: AVX2 and FMA were checked above for this CPU.
      return unsafe { dot_avx2_fma(a, b) };
    }
  }
  dot_scalar(a, b)
}

/// Eight running sums so the compiler can vectorize it (a single sum must stay in order).
pub(crate) fn dot_scalar(a: &[f32], b: &[f32]) -> f32 {
  let mut acc = [0.0f32; 8];
  let (a8, b8) = (a.as_chunks::<8>(), b.as_chunks::<8>());
  for (x, y) in a8.0.iter().zip(b8.0) {
    for ((s, x), y) in acc.iter_mut().zip(x).zip(y) {
      *s += x * y;
    }
  }
  let tail: f32 = a8.1.iter().zip(b8.1).map(|(x, y)| x * y).sum();
  acc.iter().sum::<f32>() + tail
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_avx2_fma(a: &[f32], b: &[f32]) -> f32 {
  use std::arch::x86_64::{
    _mm256_add_ps, _mm256_castps256_ps128, _mm256_extractf128_ps, _mm256_fmadd_ps, _mm256_loadu_ps, _mm256_setzero_ps,
    _mm_add_ps, _mm_add_ss, _mm_cvtss_f32, _mm_movehl_ps, _mm_shuffle_ps,
  };

  let len = a.len().min(b.len());
  let ap = a.as_ptr();
  let bp = b.as_ptr();
  let mut i = 0usize;
  let mut acc0 = _mm256_setzero_ps();
  let mut acc1 = _mm256_setzero_ps();

  // Two 8-wide accumulators hide FMA latency on 128- and 256-element inner products.
  while i + 16 <= len {
    // SAFETY: `i + 16 <= len <= a.len()` and `b.len()`, so both 8-float unaligned loads are in bounds.
    unsafe {
      let a0 = _mm256_loadu_ps(ap.add(i));
      let b0 = _mm256_loadu_ps(bp.add(i));
      let a1 = _mm256_loadu_ps(ap.add(i + 8));
      let b1 = _mm256_loadu_ps(bp.add(i + 8));
      acc0 = _mm256_fmadd_ps(a0, b0, acc0);
      acc1 = _mm256_fmadd_ps(a1, b1, acc1);
    }
    i += 16;
  }
  if i + 8 <= len {
    // SAFETY: `i + 8 <= len`, so both 8-float unaligned loads are in bounds.
    unsafe {
      let a0 = _mm256_loadu_ps(ap.add(i));
      let b0 = _mm256_loadu_ps(bp.add(i));
      acc0 = _mm256_fmadd_ps(a0, b0, acc0);
    }
    i += 8;
  }

  let sum256 = _mm256_add_ps(acc0, acc1);
  let lo = _mm256_castps256_ps128(sum256);
  let hi = _mm256_extractf128_ps::<1>(sum256);
  let sum128 = _mm_add_ps(lo, hi);
  let shuf = _mm_movehl_ps(sum128, sum128);
  let sum64 = _mm_add_ps(sum128, shuf);
  let mut total = _mm_cvtss_f32(_mm_add_ss(sum64, _mm_shuffle_ps::<0x55>(sum64, sum64)));

  while i < len {
    // SAFETY: `i < len <= a.len()` and `b.len()`.
    total += unsafe { *ap.add(i) * *bp.add(i) };
    i += 1;
  }
  total
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn dot_matches_scalar_across_lengths() {
    let a: Vec<f32> = (0..260).map(|i| ((i as f32) * 0.13).sin()).collect();
    let b: Vec<f32> = (0..260).map(|i| ((i as f32) * 0.29).cos()).collect();
    for len in [0, 1, 7, 8, 9, 15, 16, 17, 63, 64, 128, 129, 256, 258] {
      let fast = dot(&a[..len], &b[..len]);
      let ref_val = dot_scalar(&a[..len], &b[..len]);
      assert!((fast - ref_val).abs() < 1e-4, "len {len}: fast={fast} vs scalar={ref_val}");
    }
  }
}

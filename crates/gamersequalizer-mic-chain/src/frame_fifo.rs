//! The frame engines (RNNoise, DeepFilterNet, DPDFNet, the voice detectors) work on fixed frames;
//! the host's blocks have any size. Input is collected into frames here, and output handed back
//! block by block. Real-time safe: the buffers are allocated up front and only grow for a block
//! longer than they were made for.

/// RNNoise (both networks) is trained on i16-range samples, not [-1.0, 1.0].
pub(crate) const I16_SCALE: f32 = 32768.0;

/// Input collected into windows of `window` samples, one every `hop`. `window == hop`: plain
/// frames; a longer window starts with the previous one's last `window - hop` samples (zeros at
/// the start), so a frame runs as soon as one hop has arrived.
pub(crate) struct FrameInput {
  buf: Vec<f32>,
  window: usize,
  hop: usize,
}

/// Output FIFO. On blocks that are multiples of `hop` (and aligned input) it adds zero latency;
/// on the first unaligned block it switches once to one primed hop of silence so every block
/// still gets as many samples out as it put in (same lazy pattern as `EchoCanceller3::buffered`).
pub(crate) struct FrameOutput {
  buf: Vec<f32>,
  hop: usize,
  buffered: bool,
}

impl FrameInput {
  pub(crate) fn new(window: usize, hop: usize) -> Self {
    let mut input = Self { buf: Vec::with_capacity(window + hop * 4), window, hop };
    input.clear();
    input
  }

  /// Unprocessed samples waiting for the next hop (`0` when aligned to `hop`).
  pub(crate) fn pending(&self) -> usize {
    self.buf.len().saturating_sub(self.window - self.hop)
  }

  pub(crate) fn push(&mut self, samples: &[f32]) {
    self.buf.extend_from_slice(samples);
  }

  /// Like `push`, every sample times `gain`.
  pub(crate) fn push_scaled(&mut self, samples: &[f32], gain: f32) {
    self.buf.extend(samples.iter().map(|s| s * gain));
  }

  /// The next whole window, if it is in; `advance` moves on to the one after it.
  pub(crate) fn window(&self) -> Option<&[f32]> {
    self.buf.get(..self.window)
  }

  pub(crate) fn advance(&mut self) {
    self.buf.drain(..self.hop.min(self.buf.len()));
  }

  /// Nothing buffered (a longer window's overlap back to zeros).
  pub(crate) fn clear(&mut self) {
    self.buf.clear();
    self.buf.resize(self.window - self.hop, 0.0);
  }
}

impl FrameOutput {
  pub(crate) fn new(hop: usize) -> Self {
    Self { buf: Vec::with_capacity(hop * 4), hop, buffered: false }
  }

  /// Switches once to one primed hop of silence when this block does not line up with `hop`.
  /// Call at the start of a block, before pushing samples into `FrameInput` / `FrameOutput`.
  pub(crate) fn begin_block(&mut self, block_len: usize, pending_in: usize) {
    if !self.buffered && (pending_in != 0 || !block_len.is_multiple_of(self.hop)) {
      self.prime();
    }
  }

  /// Turns on the one-hop priming (no-op if already primed). Real-time safe when called with an
  /// empty buffer (`hop <= capacity`), as at the start of a block or right after `clear`.
  pub(crate) fn prime(&mut self) {
    if !self.buffered {
      self.buffered = true;
      if self.buf.is_empty() {
        self.buf.resize(self.hop, 0.0);
      } else {
        self.buf.splice(0..0, std::iter::repeat_n(0.0, self.hop));
      }
    }
  }

  #[cfg(test)]
  pub(crate) fn is_buffered(&self) -> bool {
    self.buffered
  }

  pub(crate) fn push(&mut self, sample: f32) {
    self.buf.push(sample);
  }

  pub(crate) fn extend(&mut self, samples: impl IntoIterator<Item = f32>) {
    self.buf.extend(samples);
  }

  /// Moves finished samples into `samples`.
  pub(crate) fn drain_into(&mut self, samples: &mut [f32]) {
    let n = samples.len().min(self.buf.len());
    for (dst, src) in samples.iter_mut().zip(self.buf.drain(..n)) {
      *dst = src;
    }
    // Only reachable for a block longer than the available output: silence, never the raw input.
    samples.iter_mut().skip(n).for_each(|s| *s = 0.0);
  }

  /// Nothing buffered, back to zero-latency aligned mode.
  pub(crate) fn clear(&mut self) {
    self.buf.clear();
    self.buffered = false;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Unaligned blocks switch once to one primed hop and keep length exact.
  #[test]
  fn test_frames_keep_length_and_delay_one_hop() {
    let (mut input, mut output) = (FrameInput::new(4, 4), FrameOutput::new(4));
    let signal: Vec<f32> = (1..=20).map(|i| i as f32).collect();
    let mut out = Vec::new();
    for block in signal.chunks(3) {
      output.begin_block(block.len(), input.pending());
      input.push(block);
      while let Some(frame) = input.window() {
        output.extend(frame.iter().copied());
        input.advance();
      }
      let mut done = vec![-1.0; block.len()];
      output.drain_into(&mut done);
      out.extend(done);
    }
    assert!(output.is_buffered());
    assert_eq!(out.len(), signal.len());
    assert_eq!(&out[..4], &[0.0; 4]);
    assert_eq!(&out[4..], &signal[..16]);
  }

  /// Blocks that are multiples of `hop` add zero FIFO latency.
  #[test]
  fn test_aligned_blocks_add_zero_delay() {
    let (mut input, mut output) = (FrameInput::new(8, 4), FrameOutput::new(4));
    let signal: Vec<f32> = (1..=24).map(|i| i as f32).collect();
    let mut out = Vec::new();
    for block in [4usize, 8, 0, 4, 8].into_iter() {
      let start = out.len();
      let chunk = &signal[start..start + block];
      output.begin_block(chunk.len(), input.pending());
      input.push(chunk);
      while let Some(frame) = input.window() {
        output.extend(frame[4..].iter().copied());
        input.advance();
      }
      let mut done = vec![-1.0; chunk.len()];
      output.drain_into(&mut done);
      out.extend(done);
    }
    assert!(!output.is_buffered());
    assert_eq!(out, signal);
  }

  /// Starting aligned (0 lag) and hitting an odd block mid-stream adds one hop once and never drops samples.
  #[test]
  fn test_mid_stream_odd_block_switches_to_buffered_once() {
    let (mut input, mut output) = (FrameInput::new(4, 4), FrameOutput::new(4));
    let signal: Vec<f32> = (1..=20).map(|i| i as f32).collect();
    let mut out = Vec::new();
    let mut pos = 0;
    for len in [4usize, 4, 3, 4, 5] {
      let chunk = &signal[pos..pos + len];
      pos += len;
      output.begin_block(chunk.len(), input.pending());
      input.push(chunk);
      while let Some(frame) = input.window() {
        output.extend(frame.iter().copied());
        input.advance();
      }
      let mut done = vec![-1.0; len];
      output.drain_into(&mut done);
      out.extend(done);
    }
    assert!(output.is_buffered());
    assert_eq!(out.len(), signal.len());
    // First 8 samples (two aligned 4-sample blocks) pass with 0 lag; the 3-sample block inserts 4 zeros.
    assert_eq!(&out[..8], &signal[..8]);
    assert_eq!(&out[8..12], &[0.0; 4]);
    assert_eq!(&out[12..], &signal[8..16]);
  }

  /// A window longer than the hop starts with the last one's tail, zeros at the start.
  #[test]
  fn test_overlapping_windows() {
    let mut input = FrameInput::new(4, 2);
    input.push(&[1.0, 2.0, 3.0, 4.0]);
    let mut windows = Vec::new();
    while let Some(w) = input.window() {
      windows.push(w.to_vec());
      input.advance();
    }
    assert_eq!(windows, [vec![0.0, 0.0, 1.0, 2.0], vec![1.0, 2.0, 3.0, 4.0]]);
    input.clear();
    assert_eq!(input.window(), None);
  }
}

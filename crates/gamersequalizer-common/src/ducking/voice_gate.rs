//! Quiet pauses: an optional gate on a chat stream. While the stream's voice detector hears no
//! speech the stream is lowered by `DuckTuning::voice_gate_db`, so a caller's room noise, fan and
//! keyboard fall away between sentences. It is for chats whose other side cannot clean its own
//! microphone; it does not touch the noise during speech. Runs on the audio thread of the stream
//! APO: no allocation, no locks.
//!
//! The detector decides only at the end of a 32 ms chunk, later still for a soft onset, so the gate
//! looks ahead: the stream is delayed by `voice_gate_lookahead_s` and the gain is decided on the
//! audio that has not played yet. The gate is open before the first syllable comes out, which is
//! what lets the depth be large without cutting the start of a word. The price is that delay on the
//! chat (0.15 s by default, not compensated against the game; only while the gate is on).

use super::DuckTuning;

// ---------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------

/// The delay line's capacity in seconds: the upper bound of `voice_gate_lookahead_s`.
const MAX_LOOKAHEAD_S: f32 = 0.15;
/// Channels with a delay line (7.1); a stream with more is gated without lookahead.
const MAX_CHANNELS: usize = 8;

// ---------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------

/// One per stream instance.
#[derive(Debug, Clone)]
pub struct VoiceGate {
  sample_rate: f32,
  /// Linear gain at the end of the last frame (1 = open).
  gain: f32,
  /// Seconds left of the fixed hold after the last speech. Not the ducker's learned hold: that one
  /// stretches over the pauses of a lively conversation, and here it would keep a caller's sniffing
  /// or coughing open as long as the sentences before it.
  hold_left_s: f32,
  /// The delay line, interleaved, allocated once for the channels the stream was created with.
  delay: Vec<f32>,
  channels: usize,
  /// Frames of delay in use (0 = none) and the next frame slot to swap.
  delay_frames: usize,
  pos: usize,
}

// ---------------------------------------------------------------------------------------
// Public functions
// ---------------------------------------------------------------------------------------

impl VoiceGate {
  /// `channels`: what the stream was created with, which sizes the delay line here and not on the
  /// audio thread; a block with another count is gated without lookahead.
  pub fn new(sample_rate: f32, channels: usize) -> Self {
    // A bogus rate from the engine must not give NaN coefficients.
    let sample_rate = if sample_rate.is_finite() && sample_rate >= 8000.0 { sample_rate } else { 48_000.0 };
    let channels = if (1..=MAX_CHANNELS).contains(&channels) { channels } else { 0 };
    let delay = vec![0.0; (MAX_LOOKAHEAD_S * sample_rate) as usize * channels];
    VoiceGate { sample_rate, gain: 1.0, hold_left_s: 0.0, delay, channels, delay_frames: 0, pos: 0 }
  }

  /// One block, interleaved, in place. Off (`voice_gate_db` 0) it opens again smoothly, drops the
  /// delay and then leaves the buffer alone; a settled open gate with no delay never touches it.
  pub fn process(&mut self, buf: &mut [f32], channels: usize, is_speech: bool, tuning: &DuckTuning) {
    let frames = buf.len().checked_div(channels).unwrap_or(0);
    if frames == 0 {
      return;
    }
    let wanted = self.lookahead_frames(channels, tuning);
    if wanted != self.delay_frames {
      // shortcut: switching the gate on or off, or a new lookahead, restarts the line, which is
      // one audible step of the stream; upgrade = crossfade if it is heard in daily use.
      self.delay.iter_mut().for_each(|x| *x = 0.0);
      (self.delay_frames, self.pos) = (wanted, 0);
    }
    let dt = frames as f32 / self.sample_rate;
    self.hold_left_s = if is_speech { tuning.voice_gate_hold_s } else { (self.hold_left_s - dt).max(0.0) };
    let target = if self.hold_left_s > 0.0 { 1.0 } else { 10f32.powf(-tuning.voice_gate_db / 20.0) };
    if target >= 1.0 && 1.0 - self.gain < 1e-4 {
      self.gain = 1.0;
      if self.delay_frames == 0 {
        return;
      }
    }
    let tau = if target > self.gain { tuning.voice_gate_attack_s } else { tuning.voice_gate_release_s };
    let coef = 1.0 - (-1.0 / (tau * self.sample_rate)).exp();
    let len = self.delay_frames * channels;
    for frame in buf.chunks_exact_mut(channels) {
      if let Some(slot) = self.delay.get_mut(self.pos..self.pos + channels).filter(|_| len > 0) {
        frame.iter_mut().zip(slot).for_each(|(x, d)| std::mem::swap(x, d));
        self.pos = if self.pos + channels >= len { 0 } else { self.pos + channels };
      }
      self.gain += (target - self.gain) * coef;
      frame.iter_mut().for_each(|x| *x *= self.gain);
    }
  }
}

// ---------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------

impl VoiceGate {
  /// The delay in frames: none while the gate is off or the block is not what the line was made for.
  fn lookahead_frames(&self, channels: usize, tuning: &DuckTuning) -> usize {
    if tuning.voice_gate_db <= 0.0 || channels != self.channels {
      return 0;
    }
    let frames = (tuning.voice_gate_lookahead_s * self.sample_rate) as usize;
    frames.min(self.delay.len().checked_div(channels).unwrap_or(0))
  }
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
  use super::*;

  const RATE: f32 = 48_000.0;
  const BLOCK: usize = 480;

  fn on() -> DuckTuning {
    DuckTuning { voice_gate_db: 30.0, ..DuckTuning::DEFAULT }
  }

  fn gate() -> VoiceGate {
    VoiceGate::new(RATE, 2)
  }

  /// Runs `seconds` of constant 1.0 (stereo) through the gate and returns the gain of the last frame.
  fn run(gate: &mut VoiceGate, seconds: f32, speech: bool, tuning: &DuckTuning) -> f32 {
    let mut last = 1.0;
    for _ in 0..(seconds * RATE / BLOCK as f32) as usize {
      let mut buf = vec![1.0f32; BLOCK * 2];
      gate.process(&mut buf, 2, speech, tuning);
      last = buf[buf.len() - 1];
    }
    last
  }

  #[test]
  fn off_the_buffer_is_never_touched() {
    let mut gate = gate();
    let mut buf = vec![0.25f32; BLOCK * 2];
    gate.process(&mut buf, 2, false, &DuckTuning::DEFAULT);
    assert!(buf.iter().all(|x| *x == 0.25));
  }

  #[test]
  fn it_holds_through_a_pause_then_closes_to_the_depth() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 0.1, true, &tuning);
    assert!(run(&mut gate, 0.5, false, &tuning) > 0.999, "inside the hold (1 s) nothing moves");
    let closed = run(&mut gate, 2.0, false, &tuning);
    assert!((closed - 10f32.powf(-30.0 / 20.0)).abs() < 0.01, "{closed}");
  }

  #[test]
  fn a_lively_conversation_does_not_stretch_the_hold() {
    let (mut gate, tuning) = (gate(), on());
    for _ in 0..4 {
      run(&mut gate, 0.3, true, &tuning);
      run(&mut gate, 2.0, false, &tuning);
    }
    run(&mut gate, 0.3, true, &tuning);
    assert!(run(&mut gate, 2.0, false, &tuning) < 0.1, "closes after the same hold every time");
  }

  #[test]
  fn speech_opens_it_within_a_syllable() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 2.0, false, &tuning);
    assert!(run(&mut gate, 0.05, true, &tuning) > 0.95);
  }

  /// A closed gate, then a loud marker (2.0) in the block where the detector first says speech and
  /// 1.0 around it: the loudest sample that comes out, as a share of the marker.
  fn first_syllable(tuning: &DuckTuning) -> f32 {
    let mut gate = gate();
    run(&mut gate, 2.0, false, tuning);
    let mut peak = 0.0f32;
    for n in 0..20 {
      let mut buf = vec![if n == 0 { 2.0 } else { 1.0 }; BLOCK * 2];
      gate.process(&mut buf, 2, n == 0, tuning);
      peak = peak.max(buf.iter().fold(0.0, |m, x| m.max(x.abs())));
    }
    // The marker (2.0) is the one loud sample; 1.0 around it is the stream.
    peak / 2.0
  }

  #[test]
  fn the_lookahead_opens_the_gate_before_the_first_syllable_comes_out() {
    let with = first_syllable(&on());
    let without = first_syllable(&DuckTuning { voice_gate_lookahead_s: 0.0, ..on() });
    assert!(with > 0.95, "{with}");
    assert!(without < 0.9, "no lookahead: the onset is still being lowered ({without})");
  }

  #[test]
  fn switching_it_off_opens_it_and_stops_touching_the_buffer() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 2.0, false, &tuning);
    assert!(run(&mut gate, 1.0, false, &DuckTuning::DEFAULT) > 0.999);
    let mut buf = vec![0.5f32; BLOCK * 2];
    gate.process(&mut buf, 2, false, &DuckTuning::DEFAULT);
    assert!(buf.iter().all(|x| *x == 0.5));
  }

  #[test]
  fn another_channel_count_than_created_for_is_gated_without_delay() {
    let (mut gate, tuning) = (VoiceGate::new(RATE, 6), on());
    let mut buf = vec![1.0f32; BLOCK * 2];
    gate.process(&mut buf, 2, true, &tuning);
    assert!(buf.iter().all(|x| *x == 1.0), "no delay line for a stream it was not made for");
  }
}

//! Quiet pauses: an optional gate on a chat stream. While the stream's voice detector hears no
//! speech the stream is lowered by `DuckTuning::voice_gate_db`, so a caller's room noise, fan and
//! keyboard fall away between sentences. It is for chats whose other side cannot clean its own
//! microphone; it does not touch the noise during speech. Runs on the audio thread of the stream
//! APO: no allocation, no locks.
//!
//! Two detectors listen, as in the microphone's gate: Silero decides at the end of a 32 ms chunk, later
//! still for a soft onset, RNNoise every 10 ms, and each hears words the other misses. The gate looks
//! ahead as well: the stream is delayed by `voice_gate_lookahead_s` and the gain is decided on the audio
//! that has not played yet, so the depth can be large without cutting the start of a word. The price is
//! that delay on the chat (40 ms by default, not compensated against the game; only while the gate is on).
//!
//! In a call either detector opens it (Silero from `voice_gate_prob`), but only for `HINT_S`: RNNoise takes
//! breathing for a voice. It stays open, and holds, once Silero hears clear speech (`speech_prob`). A call app's ringtone scores up to
//! 0.48 on Silero, depending on its level and on where the chunks fall, and more on RNNoise. So until
//! someone has spoken, and again `HEARD_HNS` after the last speech, it opens only on clear speech
//! (`speech_prob`) or when both detectors agree.

use super::DuckTuning;

// ---------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------

/// The delay line's capacity in seconds: the upper bound of `voice_gate_lookahead_s`.
const MAX_LOOKAHEAD_S: f32 = 0.15;
/// Speech shorter than this in a row is a burst (a knock on the mic, a click), not a word: it keeps the
/// gate open only `BURST_HOLD_S`, so a rumble does not let the chat through for the whole tuned hold.
/// A word is longer than this, so it gets the tuned hold. Measured on `zaznam.wav` (knocks) and the
/// speech recordings with `gate_sim`.
const BURST_S: f32 = 0.1;
const BURST_HOLD_S: f32 = 0.3;
/// How long after clear speech the gate still opens on `voice_gate_prob`: longer than the pauses of a
/// call, over before the next call rings. In 100 ns units, like the block time.
const HEARD_HNS: u64 = 60 * 10_000_000;
/// RNNoise hears speech from `SECOND_FRAMES` frames in a row at `SECOND_PROB`, and then for `SECOND_KEEP_FRAMES`
/// on frames at `SECOND_KEEP_PROB` (the microphone gate's thresholds for the same network).
const SECOND_PROB: f32 = 0.7;
const SECOND_FRAMES: u32 = 2;
const SECOND_KEEP_PROB: f32 = 0.2;
const SECOND_KEEP_FRAMES: u32 = 20;
/// In a call, anything short of clear speech is a hint: it opens the gate for `HINT_S` in total until
/// `HINT_REST_S` without one. Measured on 40 recordings of breathing (ESC-50, three levels) right after
/// speech, which makes Silero more sensitive: open 17 % of the time, against 54 % when Silero from 0.1
/// held it open. Holding from 0.3 gives 24 %; from 0.7 twice as many word starts are cut.
const HINT_S: f32 = 0.1;
const HINT_REST_S: f32 = 0.2;
/// Before anyone has spoken it backs a weak Silero with this many of its last six frames at `SECOND_PROB`:
/// Signal's ringtone at 10 levels x 16 chunk offsets never opened the gate.
const AGREE_FRAMES: u32 = 4;
const AGREE_WINDOW: u8 = 0b11_1111;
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
  /// Seconds of speech in a row up to now (0 = the last block was not speech).
  run_s: f32,
  /// Block time until which someone counts as having just spoken (`HEARD_HNS`). Block time and not a
  /// sum of blocks: the stream may stand still between two calls.
  heard_until_hns: u64,
  /// The second detector's last frames, newest in the lowest bit: 1 = at least `SECOND_PROB`.
  second: u8,
  /// Frames left in which RNNoise's weaker frame still counts, and its verdict on the last frame.
  second_keep: u32,
  second_voice: bool,
  /// Seconds of hints so far, and since the last one (`HINT_S`, `HINT_REST_S`).
  hint_s: f32,
  no_hint_s: f32,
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
    VoiceGate {
      sample_rate,
      gain: 1.0,
      hold_left_s: 0.0,
      run_s: 0.0,
      heard_until_hns: 0,
      second: 0,
      second_keep: 0,
      second_voice: false,
      hint_s: 0.0,
      no_hint_s: 0.0,
      delay,
      channels,
      delay_frames: 0,
      pos: 0,
    }
  }

  /// RNNoise's voice probability of one 10 ms frame, fed before `process` while the gate is on.
  pub fn hear_second(&mut self, prob: f32) {
    self.second = (self.second << 1) | u8::from(prob >= SECOND_PROB);
    self.second_voice =
      self.second.trailing_ones() >= SECOND_FRAMES || (self.second_keep > 0 && prob >= SECOND_KEEP_PROB);
    self.second_keep = if self.second_voice { SECOND_KEEP_FRAMES } else { self.second_keep.saturating_sub(1) };
  }

  /// One block, interleaved, in place. Off (`voice_gate_db` 0) it opens again smoothly, drops the
  /// delay and then leaves the buffer alone; a settled open gate with no delay never touches it.
  /// `prob`: the voice detector's last probability; `now_hns`: the block's time.
  pub fn process(&mut self, buf: &mut [f32], channels: usize, prob: f32, now_hns: u64, tuning: &DuckTuning) {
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
    let clear = prob >= tuning.speech_prob;
    let weak = prob >= tuning.voice_gate_prob;
    let in_call = self.hold_left_s > 0.0 || now_hns < self.heard_until_hns;
    let hint = if in_call {
      weak || self.second_voice
    } else {
      weak && (self.second & AGREE_WINDOW).count_ones() >= AGREE_FRAMES
    };
    if hint {
      self.hint_s += dt;
      self.no_hint_s = 0.0;
    } else {
      self.no_hint_s += dt;
      if self.no_hint_s >= HINT_REST_S {
        self.hint_s = 0.0;
      }
    }
    if clear {
      self.run_s += dt;
      if self.run_s >= BURST_S {
        self.heard_until_hns = now_hns.saturating_add(HEARD_HNS);
      }
      let hold =
        if self.run_s < BURST_S { tuning.voice_gate_hold_s.min(BURST_HOLD_S) } else { tuning.voice_gate_hold_s };
      self.hold_left_s = self.hold_left_s.max(hold);
    } else {
      self.run_s = 0.0;
      self.hold_left_s = (self.hold_left_s - dt).max(0.0);
    }
    let open = self.hold_left_s > 0.0 || (hint && self.hint_s <= HINT_S);
    let target = if open { 1.0 } else { 10f32.powf(-tuning.voice_gate_db / 20.0) };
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

  /// The detector's probability in the tests: clear speech or nothing.
  fn prob(speech: bool) -> f32 {
    if speech { 0.9 } else { 0.0 }
  }

  /// Runs `seconds` of constant 1.0 (stereo) through the gate and returns the gain of the last frame.
  fn run(gate: &mut VoiceGate, seconds: f32, speech: bool, tuning: &DuckTuning) -> f32 {
    run_at(gate, seconds, prob(speech), 0, tuning)
  }

  fn run_at(gate: &mut VoiceGate, seconds: f32, prob: f32, now_hns: u64, tuning: &DuckTuning) -> f32 {
    let mut last = 1.0;
    for _ in 0..(seconds * RATE / BLOCK as f32) as usize {
      let mut buf = vec![1.0f32; BLOCK * 2];
      gate.process(&mut buf, 2, prob, now_hns, tuning);
      last = buf[buf.len() - 1];
    }
    last
  }

  #[test]
  fn off_the_buffer_is_never_touched() {
    let mut gate = gate();
    let mut buf = vec![0.25f32; BLOCK * 2];
    gate.process(&mut buf, 2, 0.0, 0, &DuckTuning::DEFAULT);
    assert!(buf.iter().all(|x| *x == 0.25));
  }

  #[test]
  fn it_holds_through_a_pause_then_closes_to_the_depth() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 0.3, true, &tuning);
    assert!(run(&mut gate, 0.4, false, &tuning) > 0.999, "inside the hold (0.5 s) nothing moves");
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
  fn a_short_burst_does_not_hold_it_open_for_the_whole_hold() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 2.0, false, &tuning);
    run(&mut gate, 0.05, true, &tuning);
    assert!(run(&mut gate, 1.0, false, &tuning) < 0.1, "a 50 ms knock closes again");
  }

  #[test]
  fn a_ringtone_opens_it_only_right_after_speech() {
    // The highest probability Signal's ringtone reached, over levels and chunk offsets.
    const RING: f32 = 0.48;
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 2.0, false, &tuning);
    assert!(run_at(&mut gate, 0.5, RING, 0, &tuning) < 0.1, "nobody has spoken yet");
    run(&mut gate, 0.3, true, &tuning);
    run(&mut gate, 2.0, false, &tuning);
    assert!(run_at(&mut gate, 0.1, 0.15, HEARD_HNS / 2, &tuning) > 0.95, "a soft onset in the call opens it");
    run(&mut gate, 2.0, false, &tuning);
    assert!(run_at(&mut gate, 0.5, RING, HEARD_HNS + 1, &tuning) < 0.1, "the next call rings");
  }

  #[test]
  fn a_soft_first_word_opens_it_when_the_second_detector_agrees() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 2.0, false, &tuning);
    (0..3).for_each(|_| gate.hear_second(0.9));
    assert!(run_at(&mut gate, 0.1, 0.15, 0, &tuning) < 0.1, "three frames are a ringtone's note");
    gate.hear_second(0.9);
    assert!(run_at(&mut gate, 0.1, 0.05, 0, &tuning) < 0.1, "not without the first detector");
    assert!(run_at(&mut gate, 0.1, 0.15, 0, &tuning) > 0.95);
  }

  #[test]
  fn in_a_call_the_second_detector_alone_opens_it() {
    let (mut gate, tuning) = (gate(), on());
    (0..2).for_each(|_| gate.hear_second(0.9));
    run(&mut gate, 0.5, false, &tuning);
    assert!(run(&mut gate, 0.5, false, &tuning) < 0.1, "nobody has spoken yet");
    (0..30).for_each(|_| gate.hear_second(0.0));
    run(&mut gate, 0.3, true, &tuning);
    assert!(run(&mut gate, 2.0, false, &tuning) < 0.1);
    gate.hear_second(0.9);
    assert!(run(&mut gate, 0.1, false, &tuning) < 0.1, "one frame is a click");
    gate.hear_second(0.9);
    assert!(run(&mut gate, 0.1, false, &tuning) > 0.95);
  }

  #[test]
  fn breathing_does_not_keep_it_open() {
    let (mut gate, tuning) = (gate(), on());
    run(&mut gate, 0.3, true, &tuning);
    run(&mut gate, 2.0, false, &tuning);
    // RNNoise calls a breath a voice, Silero stays low.
    let mut last = 1.0;
    for _ in 0..100 {
      gate.hear_second(0.9);
      last = run_at(&mut gate, 0.01, 0.15, 0, &tuning);
    }
    assert!(last < 0.1, "{last}");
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
      gate.process(&mut buf, 2, prob(n == 0), 0, tuning);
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
    gate.process(&mut buf, 2, 0.0, 0, &DuckTuning::DEFAULT);
    assert!(buf.iter().all(|x| *x == 0.5));
  }

  #[test]
  fn another_channel_count_than_created_for_is_gated_without_delay() {
    let (mut gate, tuning) = (VoiceGate::new(RATE, 6), on());
    let mut buf = vec![1.0f32; BLOCK * 2];
    gate.process(&mut buf, 2, prob(true), 0, &tuning);
    assert!(buf.iter().all(|x| *x == 1.0), "no delay line for a stream it was not made for");
  }
}

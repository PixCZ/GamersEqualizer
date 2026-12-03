//! Learning voice leveler: brings speech to one level whatever the mic gain or how loud the user
//! talks today. It learns the speech level only from frames the voice detector heard as speech
//! (never from noise, keys or whisper, which the detector doesn't hear), fast at first and then
//! ever slower: a running mean (rate 1/n) until it has `MEMORY_FRAMES` of speech, then a fixed
//! rate, i.e. it remembers roughly the last 20 s of speech. The gain only moves while it learns,
//! so it never pumps up the noise in pauses (that is not a compressor).
//!
//! The level is learned without the input gain (Windows mic volume, `set_input_gain_db`): when
//! the volume moves, the gain compensates at once instead of relearning.

use std::collections::VecDeque;

/// 10 ms at 48 kHz.
const FRAME: usize = 480;
/// Default active speech level the output is brought to (power mean over speech frames), dBFS.
/// ITU-T P.56's reference is -26 dBov; voice chat apps expect a bit hotter.
pub const DEFAULT_TARGET_DB: f32 = -24.0;
/// Range of the user's "target loudness" setting.
pub const MIN_TARGET_DB: f32 = -36.0;
pub const MAX_TARGET_DB: f32 = -12.0;
/// A level remembered from an earlier stream counts like this many speech frames (3 s), so a loud
/// first sentence only nudges it; a level that no longer fits is replaced by the checks below.
const WARM_START_FRAMES: u32 = 300;
/// Gain range. +24 dB lifts a quiet voice on a mic set 12 dB low (private recording: own voice
/// ~-31 dBFS active level, so -12 dB needs ~+19); room noise between words stays under -80 dBFS
/// with the gate on. The cut tames a hot mic before the limiter: -6 dB left a voice at -10 dBFS
/// ~5 dB over the target (`chain::chain_report`, "+20 dB clipped"); cutting never raises noise.
pub const MAX_BOOST_DB: f32 = 24.0;
pub const MAX_CUT_DB: f32 = -18.0;
/// Speech frames before any gain is applied: one syllable is no level yet.
const MIN_FRAMES: u32 = 30;
/// Running mean up to this many speech frames (20 s), then this fixed rate: ever slower while the
/// user talks, so breathing (louder on a fresh breath, softer towards its end) barely moves the
/// gain. 6 s followed every breath (log 2026-11-15 16:15). The start is guarded separately: a
/// remembered level counts as `WARM_START_FRAMES` and is checked after 1 s (`RECHECK_DB`), and
/// settings arriving before the first word no longer restart learning (log 2026-11-15 15:38).
const MEMORY_FRAMES: u32 = 2000;
/// After `SETTLED_FRAMES` of speech (3 s), one frame moves the estimate as if it were at most this
/// far from it (a shout, a cough or a desk thump counts as a bit louder speech, not as a new
/// level). Not earlier: a first estimate from a few soft syllables must be able to jump up.
const OUTLIER_DB: f32 = 6.0;
const SETTLED_FRAMES: u32 = 300;
/// After `SETTLED_FRAMES`, a "speech" frame this far under the learned level is not the user's
/// own voice (friends or game voices leaking into the mic, echo, a word the denoiser removed) and
/// teaches nothing. Clamping it like a loud outlier was not enough: the clamp is relative to the
/// estimate, so minutes of such frames walked it down without limit (log 2026-11-06: leveler
/// pinned at +24 dB while the raw mic clipped, which the limiter then crushed).
const FOREIGN_DB: f32 = 12.0;
/// After `seed` or `relearn` the first `RECHECK_FRAMES` of speech (1 s) are also averaged as heard;
/// when that is more than `RECHECK_DB` from the kept level it replaces it (log 2026-11-15 14:47:
/// seed -34 dBFS, voice -51.5; a power mean came down so slowly, and `FOREIGN_DB` then dropped the
/// real voice, that it was still +12 dB instead of +24 after 10 s of speech).
const RECHECK_FRAMES: u32 = 100;
const RECHECK_DB: f32 = 8.0;
/// In that check one frame counts as at most this far from the kept level: a plain power mean of
/// one second jumped 10 dB on a short loud sound taken for speech (cough, laugh, bump; log
/// 2026-11-15 16:08: voice -49 dBFS, check -37, gain +20 -> +11). A level that really is off by
/// more is moved this far, and learning (not yet clamped then) does the rest within a second or two.
const RECHECK_CLAMP_DB: f32 = 12.0;
/// Per-sample smoothing of the applied gain (~100 ms), so the fast first second doesn't zip.
const GAIN_COEF: f32 = 1.0 / (48.0 * 100.0);
/// Bound on voice flags waiting for their audio to reach the leveler. They expire by time
/// (`voice_at`); 64 was too few for small host blocks (1 ms blocks x ~70 ms lead dropped flags
/// still due, so speech frames counted as non-speech).
const QUEUE_CAPACITY: usize = 1024;

pub struct VoiceLeveler {
  /// Learned speech level without the input gain, linear power; valid once `frames > 0`.
  level_pow: f32,
  /// Speech frames learned so far (saturates at `MEMORY_FRAMES`).
  frames: u32,
  /// Gain currently applied (linear) and the one it moves to.
  gain: f32,
  target_gain: f32,
  target_db: f32,
  /// Output samples processed so far.
  pos: u64,
  /// (start, end) in output samples of a block the detector heard, and whether it was speech.
  pending: VecDeque<(u64, u64, bool)>,
  acc: f32,
  acc_len: usize,
  /// Seeded or learned in this stream: a remembered level from an earlier stream no longer applies.
  started: bool,
  /// Gain in front of the chain (dB) and its power factor.
  input_gain_db: f32,
  input_pow: f32,
  /// Speech frames learned from, all time (wraps).
  speech_frames: u32,
  /// The 1 s check after `seed` / `relearn`: speech frames so far and their mean, linear power.
  fresh_frames: u32,
  fresh_raw: f32,
  /// The level the check compares against: the one kept when it started (learning moves on).
  fresh_ref: f32,
  /// The level came from `seed` or `relearn` (and the check above is due).
  prior: bool,
  /// Speech learned since the last `reset` / new stream.
  heard_here: bool,
  /// `set_hold`: an app's own gain control moves the input; and the gain then held, as its
  /// distance from the target in dB (None until there is a level to hold).
  hold: bool,
  held_over_target_db: Option<f32>,
}

impl Default for VoiceLeveler {
  fn default() -> Self {
    Self::new()
  }
}

impl VoiceLeveler {
  pub fn new() -> Self {
    Self {
      level_pow: 0.0,
      frames: 0,
      gain: 1.0,
      target_gain: 1.0,
      target_db: DEFAULT_TARGET_DB,
      pos: 0,
      pending: VecDeque::with_capacity(QUEUE_CAPACITY),
      acc: 0.0,
      acc_len: 0,
      started: false,
      input_gain_db: 0.0,
      input_pow: 1.0,
      speech_frames: 0,
      fresh_frames: 0,
      fresh_raw: 0.0,
      fresh_ref: 0.0,
      prior: false,
      heard_here: false,
      hold: false,
      held_over_target_db: None,
    }
  }

  /// Forget the learned level (leveler switched off, or a new voice).
  /// No allocation: called from the audio thread.
  pub fn reset(&mut self) {
    self.level_pow = 0.0;
    self.frames = 0;
    self.gain = 1.0;
    self.target_gain = 1.0;
    self.pos = 0; // target_db is a setting: kept
    self.pending.clear();
    self.acc = 0.0;
    self.acc_len = 0;
    self.started = false; // input gain is a setting: kept
    self.prior = false;
    self.heard_here = false;
    self.held_over_target_db = None; // the hold is a setting: kept, it takes the next level
    self.restart_check();
  }

  /// Hold: the gain stays where it is (it learns nothing and no longer compensates the input
  /// gain), so an app's own automatic gain control hears its steps and settles. The target still
  /// moves the held gain by the same dB. Without a level yet it learns one first, then holds it.
  /// No allocation: audio thread.
  pub fn set_hold(&mut self, hold: bool) {
    if hold != self.hold {
      self.hold = hold;
      self.held_over_target_db = None;
      self.update_target_gain();
    }
  }

  /// Something before the leveler changed the speech level (mic volume, denoiser, EQ, ...): learn
  /// fast again. The learned level and the gain stay; the level only counts as `MIN_FRAMES` (0.3 s)
  /// of speech, so the next windows outweigh it, and the 1 s check starts over.
  /// Ignored before any speech in this stream: settings arriving in the first blocks are no change
  /// the remembered level has seen (log 2026-11-15: every stream start cut the seed's weight).
  /// No allocation: audio thread.
  pub fn relearn(&mut self) {
    if !self.heard_here {
      return;
    }
    // Fewer frames: already learning fast (and below MIN_FRAMES there is no level to keep).
    self.frames = self.frames.min(MIN_FRAMES);
    self.prior = self.frames >= MIN_FRAMES;
    self.restart_check();
  }

  /// Applied gain in dB (0 until it has heard enough speech).
  pub fn gain_db(&self) -> f32 {
    20.0 * self.gain.max(1e-6).log10()
  }

  /// Learned speech level without the input gain (dBFS), once there is one worth remembering.
  pub fn level_db(&self) -> Option<f32> {
    // `max` hides a NaN as 1e-12 (-120 dB), which the service would save as the mic's level.
    (self.frames >= MIN_FRAMES && self.level_pow.is_finite()).then(|| 10.0 * self.level_pow.max(1e-12).log10())
  }

  /// Gain (dB) that would bring the learned speech to `DEFAULT_TARGET_DB`, whatever the user's
  /// target and the gain limits: how far the mic is from call level (the echo canceller's mic
  /// gain). None until there is a level.
  pub fn gain_to_default_db(&self) -> Option<f32> {
    self.level_db().map(|level| DEFAULT_TARGET_DB - level - self.input_gain_db)
  }

  /// Speech heard so far (ms, wraps): how long the user talked, for the automatic input gain.
  pub fn speech_ms(&self) -> u32 {
    self.speech_frames.wrapping_mul(10)
  }

  /// Gain applied to the mic before this chain (Windows mic volume), dB. The learned level stays;
  /// the applied gain follows at once (within the ~100 ms smoothing).
  pub fn set_input_gain_db(&mut self, gain_db: f32) {
    // Windows mic volumes span about -96..+30 dB; anything beyond is garbage from the mapping.
    let gain_db = gain_db.clamp(-100.0, 60.0);
    if gain_db.is_finite() && gain_db != self.input_gain_db {
      self.input_gain_db = gain_db;
      self.input_pow = 10f32.powf(gain_db / 10.0);
      self.update_target_gain();
    }
  }

  /// Output loudness the user wants (clamped to the setting's range).
  pub fn set_target_db(&mut self, target_db: f32) {
    let t = target_db.clamp(MIN_TARGET_DB, MAX_TARGET_DB);
    if t != self.target_db {
      self.target_db = t;
      self.update_target_gain();
    }
  }

  /// Start from a level learned in an earlier stream (same mic): the first word already has the
  /// right gain; it counts as 3 s of speech, and the first second replaces it if the two disagree
  /// by more than `RECHECK_DB`. Ignored once it learned here.
  pub fn seed(&mut self, level_db: f32) {
    if self.started || !level_db.is_finite() {
      return;
    }
    self.started = true;
    self.level_pow = 10f32.powf(level_db / 10.0);
    self.frames = WARM_START_FRAMES;
    self.prior = true;
    self.restart_check();
    self.update_target_gain();
    self.gain = self.target_gain;
  }

  /// Levels `samples` in place. `voice`: the detector heard speech in the block it just processed;
  /// `lead`: how many samples that audio reaches this point later (denoiser latency + lookahead).
  pub fn process(&mut self, samples: &mut [f32], voice: bool, lead: usize) {
    let len = samples.len() as u64;
    // Expired: played, and before the frame in progress (whose middle `voice_at` asks about).
    while self.pending.front().is_some_and(|&(_, end, _)| end + FRAME as u64 <= self.pos) {
      self.pending.pop_front();
    }
    if self.pending.len() >= QUEUE_CAPACITY {
      self.pending.pop_front();
    }
    let start = self.pos + lead as u64;
    self.pending.push_back((start, start + len, voice));

    for s in samples.iter_mut() {
      self.acc += *s * *s;
      self.acc_len += 1;
      if self.acc_len == FRAME {
        // This frame's middle, in output samples: was the audio there speech?
        let mid = self.pos + 1 - (FRAME / 2) as u64;
        let voiced = self.voice_at(mid);
        self.learn(self.acc / FRAME as f32, voiced);
        self.acc = 0.0;
        self.acc_len = 0;
      }
      self.pos += 1;
      self.gain += (self.target_gain - self.gain) * GAIN_COEF;
      *s *= self.gain;
    }
  }

  fn voice_at(&mut self, t: u64) -> bool {
    while self.pending.front().is_some_and(|&(_, end, _)| end <= t) {
      self.pending.pop_front();
    }
    self.pending.front().is_some_and(|&(start, _, voice)| voice && start <= t)
  }

  fn learn(&mut self, pow: f32, voice: bool) {
    // `!(pow > 1e-12)` also rejects NaN, which `pow <= 1e-12` let through.
    if !voice || !(pow > 1e-12 && pow.is_finite()) || self.held_over_target_db.is_some() {
      return;
    }
    let pow = pow / self.input_pow;
    self.heard_here = true;
    if self.prior && self.fresh_frames < RECHECK_FRAMES {
      self.fresh_frames += 1;
      let limit = 10f32.powf(RECHECK_CLAMP_DB / 10.0);
      let heard = pow.clamp(self.fresh_ref / limit, self.fresh_ref * limit);
      self.fresh_raw += (heard - self.fresh_raw) / self.fresh_frames as f32;
      let apart_db = 10.0 * (self.fresh_raw / self.fresh_ref.max(1e-12)).log10();
      if self.fresh_frames == RECHECK_FRAMES && apart_db.abs() > RECHECK_DB {
        self.speech_frames = self.speech_frames.wrapping_add(1);
        self.level_pow = self.fresh_raw;
        self.frames = RECHECK_FRAMES;
        self.update_target_gain();
        return;
      }
    }
    let pow = if self.frames >= SETTLED_FRAMES {
      if pow < self.level_pow / 10f32.powf(FOREIGN_DB / 10.0) {
        return;
      }
      let limit = 10f32.powf(OUTLIER_DB / 10.0);
      pow.clamp(self.level_pow / limit, self.level_pow * limit)
    } else {
      pow
    };
    self.speech_frames = self.speech_frames.wrapping_add(1);
    self.started = true;
    self.frames = (self.frames + 1).min(MEMORY_FRAMES);
    self.level_pow += (pow - self.level_pow) / self.frames as f32;
    self.update_target_gain();
  }

  fn restart_check(&mut self) {
    self.fresh_frames = 0;
    self.fresh_raw = 0.0;
    self.fresh_ref = self.level_pow;
  }

  fn update_target_gain(&mut self) {
    let gain_db = match (self.held_over_target_db, self.level_db()) {
      (Some(over), _) => self.target_db + over,
      (None, Some(level)) => self.target_db - level - self.input_gain_db,
      (None, None) => return,
    };
    let gain_db = gain_db.clamp(MAX_CUT_DB, MAX_BOOST_DB);
    self.target_gain = 10f32.powf(gain_db / 20.0);
    if self.hold && self.held_over_target_db.is_none() {
      self.held_over_target_db = Some(gain_db - self.target_db);
    }
  }
}

#[cfg(test)]
mod tests;

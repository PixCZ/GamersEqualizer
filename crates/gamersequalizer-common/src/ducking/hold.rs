//! The hold of a talk spurt, shared by what reacts to someone talking: the game's ducker (`gain.rs`)
//! and the quiet-pauses gate (`voice_gate.rs`). A pause shorter than the hold stays in the talk.
//! The hold is the tuned one, longer in a lively conversation: it covers the pauses its answers came
//! after (`PAUSES`, up to `HOLD_MAX_S`), until a pause long enough to end the conversation
//! (`PAUSE_END_S`). No allocation: it runs on the audio thread.

// ---------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------

/// The hold grows to cover the second-longest of this many last pauses in the talk that outlasted
/// the tuned hold: a lively conversation stays lowered between its sentences instead of coming back
/// and going down again (the user, 2026-12-17). The second-longest, so one long pause alone does not
/// lengthen it, and the hold grows only after two pauses that needed it.
pub(super) const PAUSES: usize = 8;
/// A pause longer than this ended the conversation rather than waited for an answer: the pauses are
/// forgotten and the next lone sentence gets the tuned hold again (the user, 2026-12-17).
pub(super) const PAUSE_END_S: f32 = 15.0;
/// Added to the pause the hold covers, so the next answer of about that length still lands in it.
const HOLD_MARGIN_S: f32 = 0.5;
/// The longest hold learned: the game comes back at most this long after the last word.
pub(super) const HOLD_MAX_S: f32 = 8.0;

// ---------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------

/// All of it depends on past audio and starts over with `Default`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SpurtHold {
  /// Hold left after the last talking block, seconds: pauses shorter than this stay in the spurt.
  left_s: f32,
  /// Quiet since the last talking block, seconds; `None` before the first talk.
  quiet_s: Option<f32>,
  /// The last `PAUSES` pauses that outlasted the tuned hold (0 = not seen since the last end),
  /// the next one to replace, and the hold they ask for (0 = the tuned one).
  pauses: [f32; PAUSES],
  next_pause: usize,
  learned_s: f32,
}

// ---------------------------------------------------------------------------------------
// Public functions
// ---------------------------------------------------------------------------------------

impl SpurtHold {
  /// One block of `dt` seconds. `enabled` false drops the hold at once (the feature is off).
  /// `tuned_s` is the tuned hold.
  pub(super) fn update(&mut self, talking: bool, enabled: bool, dt: f32, tuned_s: f32) {
    self.learn_pause(talking, dt, tuned_s);
    self.left_s = match (talking, enabled) {
      (true, _) => tuned_s.max(self.learned_s),
      (false, true) => (self.left_s - dt).max(0.0),
      (false, false) => 0.0,
    };
  }

  /// Whether the spurt goes on: talking, or inside the hold after it.
  pub(super) fn holding(&self) -> bool {
    self.left_s > 0.0
  }

  /// Measures the quiet between talking blocks and, when talk resumes after a pause longer than
  /// the tuned hold, remembers it and works out the hold the last `PAUSES` ask for. Runs only at
  /// the start of talk; sorts 8 values on the stack, no allocation.
  fn learn_pause(&mut self, talking: bool, dt: f32, tuned_s: f32) {
    if !talking {
      self.quiet_s = self.quiet_s.map(|q| (q + dt).min(PAUSE_END_S + 1.0));
      return;
    }
    let pause = self.quiet_s.replace(0.0).unwrap_or(0.0);
    if pause < tuned_s {
      return; // inside the tuned hold anyway (also the gaps between words)
    }
    if pause > PAUSE_END_S {
      (self.pauses, self.next_pause, self.learned_s) = ([0.0; PAUSES], 0, 0.0);
      return;
    }
    if let Some(slot) = self.pauses.get_mut(self.next_pause) {
      *slot = pause;
    }
    self.next_pause = (self.next_pause + 1) % PAUSES;
    let mut sorted = self.pauses;
    sorted.sort_by(f32::total_cmp);
    let second_longest = sorted.get(PAUSES - 2).copied().unwrap_or(0.0);
    self.learned_s = if second_longest > 0.0 { (second_longest + HOLD_MARGIN_S).min(HOLD_MAX_S) } else { 0.0 };
  }
}

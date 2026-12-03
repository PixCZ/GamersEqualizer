use super::*;

const SR: usize = 48_000;

/// Speech stand-in: a 200 Hz tone at `rms_db`, flagged as voice.
fn tone(secs: f32, rms_db: f32) -> Vec<f32> {
  let amp = 10f32.powf(rms_db / 20.0) * std::f32::consts::SQRT_2;
  (0..(secs * SR as f32) as usize).map(|i| amp * (i as f32 * 200.0 * std::f32::consts::TAU / SR as f32).sin()).collect()
}

fn run(lv: &mut VoiceLeveler, x: &[f32], voice: bool) -> Vec<f32> {
  let mut out = x.to_vec();
  out.chunks_mut(FRAME).for_each(|b| lv.process(b, voice, 0));
  out
}

fn rms_db(x: &[f32]) -> f32 {
  10.0 * (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).max(1e-12).log10()
}

#[test]
fn quiet_voice_reaches_the_target_within_a_second_or_two() {
  let mut lv = VoiceLeveler::new();
  let out = run(&mut lv, &tone(3.0, -38.0), true);
  let last = &out[2 * SR..];
  assert!((rms_db(last) - DEFAULT_TARGET_DB).abs() < 0.5, "{:.1} dBFS", rms_db(last));
}

/// A NaN frame must not become the learned level (it read as -120 dB, +24 dB gain, and the
/// service saved it for every later stream).
#[test]
fn a_nan_frame_teaches_nothing() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(2.0, -30.0), true);
  let learned = lv.level_db();
  let mut bad = vec![f32::NAN; FRAME];
  lv.process(&mut bad, true, 0);
  assert_eq!(lv.level_db(), learned);
  lv.set_input_gain_db(f32::INFINITY);
  assert!(lv.gain_db().is_finite());
}

/// Regression: 1 ms host blocks with a 70 ms denoiser lead. The 64-entry queue dropped every
/// voice flag before its audio arrived, so the leveler never learned.
#[test]
fn small_blocks_with_a_long_lead_still_learn() {
  let mut lv = VoiceLeveler::new();
  let mut x = tone(3.0, -38.0);
  x.chunks_mut(SR / 1000).for_each(|b| lv.process(b, true, 70 * SR / 1000));
  assert!(lv.level_db().is_some(), "nothing learned");
  assert!((rms_db(&x[2 * SR..]) - DEFAULT_TARGET_DB).abs() < 1.0, "{:.1} dBFS", rms_db(&x[2 * SR..]));
}

#[test]
fn noise_without_voice_teaches_nothing() {
  let mut lv = VoiceLeveler::new();
  let out = run(&mut lv, &tone(3.0, -50.0), false);
  assert_eq!(lv.gain_db(), 0.0);
  assert!((rms_db(&out) + 50.0).abs() < 0.1);
}

#[test]
fn boost_is_capped() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(3.0, -70.0), true);
  assert!((lv.gain_db() - MAX_BOOST_DB).abs() < 0.1, "{:.1} dB", lv.gain_db());
}

#[test]
fn a_shout_after_learning_barely_moves_the_gain() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(10.0, -36.0), true);
  let before = lv.gain_db();
  run(&mut lv, &tone(0.5, -6.0), true);
  let after = lv.gain_db();
  assert!(before - after < 1.5, "{before:.1} -> {after:.1} dB");
}

#[test]
fn breathing_barely_moves_the_gain_once_settled() {
  // Log 2026-11-15 16:15: a fresh breath is louder, the end of it softer; 6 s of memory followed
  // every breath (0.7 dB swing here, 20 s: 0.3).
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(30.0, -40.0), true);
  let (mut lo, mut hi) = (f32::MAX, f32::MIN);
  for _ in 0..8 {
    for (secs, db) in [(1.0, -37.0), (1.5, -40.0), (1.5, -43.0)] {
      run(&mut lv, &tone(secs, db), true);
      lo = lo.min(lv.gain_db());
      hi = hi.max(lv.gain_db());
    }
  }
  assert!(hi - lo < 0.5, "gain swung {lo:.1} .. {hi:.1} dB");
}

#[test]
fn a_softer_day_is_followed_slowly_but_surely() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(60.0, -30.0), true);
  let normal = lv.gain_db();
  // 10 dB quieter after a minute of talking: a few softer sentences (or the end of a breath) barely
  // move the gain; a voice that stays softer is followed within about a minute of speech.
  run(&mut lv, &tone(6.0, -40.0), true);
  let early = lv.gain_db() - normal;
  assert!(early > 0.5 && early < 3.0, "{normal:.1} -> {:.1} dB", lv.gain_db());
  run(&mut lv, &tone(84.0, -40.0), true);
  let quieter = lv.gain_db();
  assert!((quieter - normal - 10.0).abs() < 1.0, "{normal:.1} -> {quieter:.1} dB");
}

#[test]
fn a_loud_first_sentence_doesnt_hold_the_level_up() {
  // Log 2026-11-15 15:38: a first second at -44.5 dBFS, then the normal voice at ~-50.
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(1.0, -40.5), true); // 4 dB above the log, so +24 dB does not cap it
  let out = run(&mut lv, &tone(11.0, -46.0), true);
  assert!((rms_db(&out[9 * SR..]) - DEFAULT_TARGET_DB).abs() < 1.0, "{:.1} dBFS", rms_db(&out[9 * SR..]));
}

#[test]
fn voice_flags_are_applied_after_the_lead() {
  // The detector hears speech `lead` early: audio still on its way (silence) must not be learned.
  let lead = 4800;
  let mut lv = VoiceLeveler::new();
  let mut x = vec![1e-4f32; SR]; // -80 dBFS hiss, flagged as voice only through the lead
  x.extend(tone(2.0, -36.0));
  let mut out = x.clone();
  let mut pos = 0;
  for b in out.chunks_mut(FRAME) {
    let ahead = pos + lead; // the detector hears this far ahead
    lv.process(b, ahead >= SR, lead);
    pos += FRAME;
  }
  let last = &out[2 * SR..];
  assert!((rms_db(last) - DEFAULT_TARGET_DB).abs() < 0.5, "{:.1} dBFS", rms_db(last));
}

#[test]
fn quiet_foreign_voices_in_long_pauses_dont_walk_the_level_down() {
  // Own voice at -30 dBFS, then 5 min of friends/game voices leaking in at -50, flagged as voice.
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(10.0, -30.0), true);
  let before = lv.gain_db();
  run(&mut lv, &tone(300.0, -50.0), true);
  assert!((lv.gain_db() - before).abs() < 0.5, "{before:.1} -> {:.1} dB", lv.gain_db());
  // The own voice afterwards is still at the target from its first word.
  let out = run(&mut lv, &tone(0.5, -30.0), true);
  assert!((rms_db(&out) - DEFAULT_TARGET_DB).abs() < 0.5, "{:.1} dBFS", rms_db(&out));
}

#[test]
fn a_remembered_level_applies_at_once_and_still_adapts_quickly() {
  let mut lv = VoiceLeveler::new();
  lv.seed(-36.0);
  assert!((lv.gain_db() - 12.0).abs() < 0.1, "first word already gets the gain");
  // Today the voice is 6 dB louder: the first second only nudges it (the seed counts as 3 s; a
  // loud first sentence must not drop the gain, log 2026-11-15 15:38), then it follows smoothly.
  run(&mut lv, &tone(1.0, -30.0), true);
  assert!(lv.gain_db() > 9.0 && lv.gain_db() < 11.5, "{:.1} dB", lv.gain_db());
  run(&mut lv, &tone(11.0, -30.0), true);
  assert!((lv.gain_db() - 6.0).abs() < 1.0, "{:.1} dB", lv.gain_db());
  // A seed never overrides what this stream learned.
  let learned = lv.gain_db();
  lv.seed(-50.0);
  assert_eq!(lv.gain_db(), learned);
}

#[test]
fn a_loud_first_second_barely_dips_a_remembered_gain() {
  // Log 2026-11-15 15:38: remembered -51.5 dBFS (+24 dB), first second at -44.5, then ~-50.
  let mut lv = VoiceLeveler::new();
  lv.seed(-51.5);
  lv.relearn(); // settings arriving at the stream start
  run(&mut lv, &tone(1.0, -44.5), true);
  let mut lowest = lv.gain_db();
  for _ in 0..8 {
    run(&mut lv, &tone(0.5, -50.0), true);
    lowest = lowest.min(lv.gain_db());
  }
  assert!(lowest > 20.0, "dipped to {lowest:.1} dB (was +17 dB)");
  assert!(lv.gain_db() > 23.0, "{:.1} dB after 5 s", lv.gain_db());
}

#[test]
fn a_short_loud_sound_in_the_first_second_keeps_the_remembered_level() {
  // Log 2026-11-15 16:08: voice and remembered level -49 dBFS, a short loud sound taken for speech.
  let mut lv = VoiceLeveler::new();
  lv.seed(-45.0);
  let mut x = tone(0.5, -45.0);
  x.extend(tone(0.03, -10.0));
  x.extend(tone(0.6, -45.0));
  run(&mut lv, &x, true);
  assert!(lv.gain_db() > 19.0, "{:.1} dB (was +11)", lv.gain_db());
}

#[test]
fn settings_arriving_before_the_first_word_keep_the_remembered_level() {
  // Log 2026-11-15: every stream start saw "voice EQ changed" before any speech.
  let mut lv = VoiceLeveler::new();
  lv.seed(-36.0);
  lv.relearn();
  run(&mut lv, &tone(1.1, -30.0), true);
  assert!(lv.gain_db() > 9.0, "{:.1} dB", lv.gain_db());
}

#[test]
fn a_far_off_remembered_level_is_replaced_after_a_second_of_speech() {
  // Log 2026-11-15: remembered -34 dBFS, today's voice -51.5 (mic further away, other model).
  let mut lv = VoiceLeveler::new();
  lv.seed(-34.0);
  run(&mut lv, &tone(2.5, -51.5), true); // the check moves it 12 dB, learning the rest
  assert!(lv.gain_db() > 23.5, "{:.1} dB", lv.gain_db());
  // The same after "learning fast again" with a level that no longer fits.
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(60.0, -34.0), true);
  lv.relearn();
  let out = run(&mut lv, &tone(2.0, -46.0), true);
  assert!((rms_db(&out[3 * SR / 2..]) - DEFAULT_TARGET_DB).abs() < 0.5, "{:.1} dBFS", rms_db(&out[3 * SR / 2..]));
}

#[test]
fn a_settings_change_keeps_the_gain_and_learns_fast_again() {
  let settled = || {
    let mut lv = VoiceLeveler::new();
    run(&mut lv, &tone(60.0, -30.0), true); // fully settled: the slowest rate
    lv
  };
  let before = settled().gain_db();
  // Mic volume turned up 10 dB.
  let mut lv = settled();
  lv.relearn();
  assert!((lv.gain_db() - before).abs() < 0.01, "level and gain kept");
  lv.seed(-50.0); // the remembered level from an earlier stream must not come back
  let out = run(&mut lv, &tone(2.0, -20.0), true);
  // The 1 s check replaces the level; the gain follows within its ~100 ms smoothing.
  assert!((rms_db(&out[13 * SR / 10..]) - DEFAULT_TARGET_DB).abs() < 1.0, "{:.1} dBFS", rms_db(&out[13 * SR / 10..]));
  // Mic volume turned down 10 dB: replaced after 1 s of speech, far faster than without the
  // restart.
  let (mut fast, mut slow) = (settled(), settled());
  fast.relearn();
  run(&mut fast, &tone(1.5, -40.0), true);
  run(&mut slow, &tone(1.5, -40.0), true);
  assert!((fast.gain_db() - before - 10.0).abs() < 1.0, "{:.1} dB", fast.gain_db() - before);
  assert!(slow.gain_db() - before < 2.0, "{:.1} dB", slow.gain_db() - before);
}

#[test]
fn an_input_gain_change_is_compensated_at_once() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(10.0, -30.0), true);
  let learned = lv.level_db().unwrap();
  // Windows mic volume down 10 dB: the input drops 10 dB and the leveler is told so.
  lv.set_input_gain_db(-10.0);
  let out = run(&mut lv, &tone(1.0, -40.0), true);
  assert!((rms_db(&out[SR / 2..]) - DEFAULT_TARGET_DB).abs() < 0.3, "{:.1} dBFS", rms_db(&out[SR / 2..]));
  assert!((lv.level_db().unwrap() - learned).abs() < 0.1, "the level without the gain stays");
  assert_eq!(lv.speech_ms(), 11_000);
  // Regression: clamped at -60 dB, a mic volume near the bottom (Windows reaches ~-96 dB) was
  // taken as up to 36 dB louder than it is.
  lv.set_input_gain_db(-90.0);
  assert_eq!(lv.input_gain_db, -90.0);
  lv.set_input_gain_db(-500.0);
  assert_eq!(lv.input_gain_db, -100.0);
}

#[test]
fn a_hold_keeps_the_gain_while_the_input_moves() {
  let mut lv = VoiceLeveler::new();
  run(&mut lv, &tone(10.0, -30.0), true);
  let learned = (lv.level_db().unwrap(), lv.gain_db());
  lv.set_hold(true);
  // An app raises the Windows volume 10 dB: the gain stays, the app hears its step.
  lv.set_input_gain_db(10.0);
  let out = run(&mut lv, &tone(5.0, -20.0), true);
  assert!((lv.gain_db() - learned.1).abs() < 0.05, "{:.1} -> {:.1} dB", learned.1, lv.gain_db());
  assert!((rms_db(&out[SR..]) - (DEFAULT_TARGET_DB + 10.0)).abs() < 0.3, "{:.1} dBFS", rms_db(&out[SR..]));
  assert_eq!(lv.level_db().unwrap(), learned.0, "nothing learned while held");
  // The user's target still moves the held gain by the same dB.
  lv.set_target_db(DEFAULT_TARGET_DB - 6.0);
  run(&mut lv, &tone(1.0, -20.0), true);
  assert!((lv.gain_db() - (learned.1 - 6.0)).abs() < 0.05, "{:.1} dB", lv.gain_db());
  // Released: the input gain is compensated again, at once.
  lv.set_hold(false);
  let out = run(&mut lv, &tone(1.0, -20.0), true);
  assert!((rms_db(&out[SR / 2..]) - (DEFAULT_TARGET_DB - 6.0)).abs() < 0.3, "{:.1} dBFS", rms_db(&out[SR / 2..]));

  // Held before any level: it learns one first, then holds that gain.
  let mut lv = VoiceLeveler::new();
  lv.set_hold(true);
  run(&mut lv, &tone(3.0, -36.0), true);
  let held = lv.gain_db();
  assert!((held - 12.0).abs() < 1.0, "{held:.1} dB");
  lv.set_input_gain_db(-6.0);
  run(&mut lv, &tone(1.0, -42.0), true);
  assert!((lv.gain_db() - held).abs() < 0.05, "{held:.1} -> {:.1} dB", lv.gain_db());
}

#[test]
fn target_setting_moves_the_output() {
  let mut lv = VoiceLeveler::new();
  lv.set_target_db(-18.0);
  let out = run(&mut lv, &tone(3.0, -36.0), true);
  assert!((rms_db(&out[2 * SR..]) + 18.0).abs() < 0.5);
  lv.set_target_db(-80.0); // clamped; the applied gain then ramps there
  let target = 20.0 * lv.target_gain.log10();
  assert!((target - (MIN_TARGET_DB + 36.0)).abs() < 0.5, "{target:.1} dB");
}

use super::*;

#[test]
fn a_second_update_click_starts_no_second_installer() {
  let (mut started, t0) = (None, Instant::now());
  assert!(claim_update(&mut started, t0), "the first click starts it");
  assert!(!claim_update(&mut started, t0 + Duration::from_secs(5)), "a double click does not");
  assert!(!claim_update(&mut started, t0 + UPDATE_GUARD - Duration::from_millis(1)));
  assert!(claim_update(&mut started, t0 + UPDATE_GUARD), "much later it may run again");
  // A start that failed (cancelled UAC prompt) is released: the next click tries again.
  started = None;
  assert!(claim_update(&mut started, t0 + UPDATE_GUARD + Duration::from_secs(1)));
}

#[test]
fn first_default_output_is_learned_not_flagged() {
  let mut memory = HealthMemory::default();
  let (issues, changed) = evaluate(&mut memory, &snap("hp", &["hp", "tv"]));
  assert!(issues.is_empty());
  assert!(changed);
  assert_eq!(memory.expected_output.as_deref(), Some("hp"));
}

#[test]
fn output_moved_away_while_expected_is_connected_is_flagged() {
  let mut memory = HealthMemory { expected_output: Some("hp".into()), ..Default::default() };
  let (issues, _) = evaluate(&mut memory, &snap("tv", &["hp", "tv"]));
  assert_eq!(issues.len(), 1);
  assert_eq!(
    issues[0].fixes()[0].1,
    Fix::SwitchOutput("hp".into()),
    "first action switches back to the expected output"
  );
}

/// Tester report: a USB headset plugged in, Windows switched to it, the tray kept warning.
#[test]
fn output_plugged_in_and_switched_to_becomes_expected() {
  let mut memory = HealthMemory { expected_output: Some("hp".into()), ..Default::default() };
  assert!(evaluate(&mut memory, &snap("hp", &["hp"])).0.is_empty());
  let (issues, changed) = evaluate(&mut memory, &snap("usb", &["hp", "usb"]));
  assert!(issues.is_empty() && changed);
  assert_eq!(memory.expected_output.as_deref(), Some("usb"));
  // An app moving the default to an output that was there all along is still flagged.
  assert_eq!(evaluate(&mut memory, &snap("hp", &["hp", "usb"])).0.len(), 1);
}

/// Notebook report: a monitor waking from standby counted as plugged in, became the expected
/// output, and the user's switch back to the headphones was flagged for 13 minutes.
#[test]
fn output_that_comes_back_is_not_taken_for_a_new_one() {
  let mut memory = HealthMemory { expected_output: Some("hp".into()), ..Default::default() };
  assert!(evaluate(&mut memory, &snap("hp", &["hp", "tv"])).0.is_empty());
  assert!(evaluate(&mut memory, &snap("hp", &["hp"])).0.is_empty(), "the monitor goes away");
  // It returns, Windows switches to it: flagged, and the headphones stay expected.
  assert_eq!(evaluate(&mut memory, &snap("tv", &["hp", "tv"])).0.len(), 1);
  assert_eq!(memory.expected_output.as_deref(), Some("hp"));
}

#[test]
fn switch_found_at_start_is_flagged() {
  let mut memory = HealthMemory { expected_output: Some("hp".into()), ..Default::default() };
  assert_eq!(evaluate(&mut memory, &snap("usb", &["hp", "usb"])).0.len(), 1);
}

#[test]
fn unplugged_expected_output_is_not_flagged() {
  let mut memory = HealthMemory { expected_output: Some("hp".into()), ..Default::default() };
  let (issues, _) = evaluate(&mut memory, &snap("tv", &["tv"]));
  assert!(issues.is_empty());
  assert_eq!(memory.expected_output.as_deref(), Some("hp"), "kept for when it comes back");
}

#[test]
fn spatial_off_is_flagged_only_where_it_was_seen_on() {
  let mut memory = HealthMemory::default();
  let mut s = snap("hp", &["hp"]);
  s.spatial = SpatialAudioStatus::Disabled;
  assert!(evaluate(&mut memory, &s).0.is_empty(), "never seen on: user's choice");

  s.spatial = SpatialAudioStatus::Active;
  evaluate(&mut memory, &s);
  s.spatial = SpatialAudioStatus::Disabled;
  let (issues, _) = evaluate(&mut memory, &s);
  assert!(matches!(issues.as_slice(), [Issue::SpatialOff { .. }]));

  s.spatial = SpatialAudioStatus::Unsupported;
  assert!(evaluate(&mut memory, &s).0.is_empty(), "no verdict when Windows can't be asked");
}

#[test]
fn spatial_format_is_learned_then_a_different_one_is_flagged_until_kept() {
  let fmt = |id: &str, name: &str| SpatialFormat { id: id.into(), name: name.into() };
  let atmos = fmt("1459ac38-3875-49bf-bb59-0fe80f4d395d", "Dolby Atmos for Headphones");
  let sonic = fmt("b53d940c-b846-4831-9f76-d102b9b725a0", "Windows Sonic");
  let mut memory = HealthMemory::default();
  let mut s = snap("hp", &["hp"]);
  s.spatial = SpatialAudioStatus::Active;
  s.spatial_format = Some(atmos.clone());
  let (issues, changed) = evaluate(&mut memory, &s);
  assert!(issues.is_empty() && changed, "first format seen is the user's");

  s.spatial_format = Some(sonic.clone());
  let (issues, _) = evaluate(&mut memory, &s);
  let [issue @ Issue::SpatialChanged { .. }] = issues.as_slice() else { panic!("expected a change: {issues:?}") };
  assert!(issue.title().contains("Windows Sonic") && issue.title().contains("Dolby Atmos"));
  assert_eq!(issue.fixes()[0].1, Fix::OpenSpatialSettings);
  assert_eq!(issue.fixes()[1].1, Fix::KeepSpatial("hp".into(), sonic.clone()));

  s.spatial_format = None;
  assert!(evaluate(&mut memory, &s).0.is_empty(), "format unknown: no verdict");

  s.spatial = SpatialAudioStatus::Disabled;
  let (issues, _) = evaluate(&mut memory, &s);
  assert!(issues[0].title().contains("Dolby Atmos for Headphones"), "off names the lost format");

  memory.spatial_formats.insert("hp".into(), sonic.clone());
  s.spatial = SpatialAudioStatus::Active;
  s.spatial_format = Some(sonic);
  assert!(evaluate(&mut memory, &s).0.is_empty(), "kept");
}

#[test]
fn old_memory_without_formats_still_loads() {
  let memory: HealthMemory = serde_json::from_str(r#"{"spatial_on":["hp"]}"#).unwrap();
  assert!(memory.spatial_on.contains("hp") && memory.spatial_formats.is_empty());
}

#[test]
fn ignored_mic_problems_stay_hidden_until_a_new_build() {
  let mut s = snap("hp", &["hp"]);
  s.apo = Some((ApoStatus::NotInstalled, "build1".into()));
  let mut memory = HealthMemory::default();
  let (issues, _) = evaluate(&mut memory, &s);
  let Some(Fix::Ignore(key)) = issues[0].fixes().pop().map(|(_, f)| f) else { panic!("no ignore action") };
  memory.ignored.insert(key);
  assert!(evaluate(&mut memory, &s).0.is_empty());

  s.apo = Some((ApoStatus::NotInstalled, "build2".into()));
  assert_eq!(evaluate(&mut memory, &s).0.len(), 1);
}

#[test]
fn selected_mic_not_default_is_flagged_while_connected() {
  let mut s = snap("hp", &["hp"]);
  s.mics = vec![dev("mic1"), dev("mic2")];
  s.picked_mic = Some("mic1".into());
  s.default_mic = Some("mic2".into());
  let mut memory = HealthMemory::default();
  assert!(matches!(evaluate(&mut memory, &s).0.as_slice(), [Issue::NotDefaultMic { .. }]));

  s.mics = vec![dev("mic2")];
  assert!(evaluate(&mut memory, &s).0.is_empty(), "unplugged mic");

  // No pick: the mic the app works with behind a virtual default is not flagged.
  s.mics = vec![dev("mic1"), dev("mic2")];
  (s.picked_mic, s.mic_in_use) = (None, Some("mic1".into()));
  assert!(evaluate(&mut memory, &s).0.is_empty(), "the app's own choice");
}

#[test]
fn output_eq_missing_on_a_new_device_is_flagged_only_if_used_elsewhere() {
  let mut memory = HealthMemory::default();
  let mut s = snap("hp", &["hp"]);
  s.output = Some("hp".into());
  s.out_apo = Some((ApoStatus::NotOnThisMic, false));
  assert!(evaluate(&mut memory, &s).0.is_empty(), "never set up on any output: user's choice");
  s.out_apo = Some((ApoStatus::NotOnThisMic, true));
  let (issues, _) = evaluate(&mut memory, &s);
  assert!(matches!(issues.as_slice(), [Issue::OutputProcessing { .. }]));
  let Some(Fix::Ignore(key)) = issues[0].fixes().pop().map(|(_, f)| f) else { panic!("no ignore action") };
  memory.ignored.insert(key);
  assert!(evaluate(&mut memory, &s).0.is_empty());
}

#[test]
fn output_eq_warning_names_the_output_it_checked() {
  let mut memory = HealthMemory::default();
  // Master is the headphones; Windows' default is a virtual device (Sonar).
  let mut s = snap("sonar", &["hp", "sonar"]);
  s.output = Some("hp".into());
  s.out_apo = Some((ApoStatus::NotOnThisMic, true));
  let (issues, _) = evaluate(&mut memory, &s);
  let [Issue::OutputProcessing { device_name, key }] = issues.as_slice() else { panic!("got {issues:?}") };
  assert_eq!((device_name.as_str(), key.as_str()), ("HP", "out_apo:hp"));
}

#[test]
fn silenced_mic_offers_the_matching_fix() {
  let issue = |why| Issue::MicSilenced { why, apps: "Discord.exe".into(), mic_id: Some("mic".into()) };
  assert_eq!(issue(Silenced::Muted).fixes()[0].1, Fix::UnmuteMic("mic".into()));
  assert_eq!(issue(Silenced::ZeroVolume).fixes()[0].1, Fix::RaiseMicVolume("mic".into()));
  assert_eq!(issue(Silenced::NoMicrophone).fixes()[0].1, Fix::OpenSoundSettings);
  assert_eq!(issue(Silenced::Muted).notify_key(), issue(Silenced::ZeroVolume).notify_key());
}

#[test]
fn recording_apps_are_shortened_for_the_title() {
  let apps = |n: usize| (1..=n).map(|i| format!("app{i}.exe")).collect::<Vec<_>>();
  assert_eq!(join_apps(&apps(1)), "app1.exe");
  assert_eq!(join_apps(&apps(2)), "app1.exe, app2.exe");
  assert_eq!(join_apps(&apps(4)), "app1.exe, app2.exe +2");
}

#[test]
fn confirmer_needs_consecutive_checks_and_drops_at_once() {
  let issue = Issue::SpatialOff { device_id: "hp".into(), device_name: "HP".into(), format: None };
  let mut c = Confirmer::default();
  assert!(c.update(vec![issue.clone()]).is_empty());
  assert_eq!(c.update(vec![issue.clone()]), vec![issue.clone()]);
  assert!(c.update(vec![]).is_empty());
  assert!(c.update(vec![issue]).is_empty(), "streak restarts after a gap");
}

#[test]
fn memory_survives_corrupt_file_and_roundtrips() {
  let dir = std::env::temp_dir().join(format!("ge_health_test_{}", std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  std::fs::write(dir.join(FILE), "{ nope").unwrap();
  assert_eq!(HealthMemory::load_or_default(&dir), HealthMemory::default());

  remember_output(&dir, "hp");
  assert_eq!(HealthMemory::load_or_default(&dir).expected_output.as_deref(), Some("hp"));
  let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_field_from_a_newer_version_survives_load_and_save() {
  let dir = std::env::temp_dir().join(format!("ge_health_newer_{}", std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  std::fs::write(dir.join(FILE), r#"{"expected_output":"hp","future_check":{"seen":3}}"#).unwrap();

  remember_output(&dir, "phones");
  let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(FILE)).unwrap()).unwrap();
  assert_eq!(saved["future_check"]["seen"], 3);
  assert_eq!(saved["expected_output"], "phones");
  let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn effect_listed_but_silent_while_in_use_is_flagged() {
  let mut watch = RunWatch::default();
  watch.watch(Some(("mic".into(), "MIC".into())));
  assert_eq!(watch.update(Flow::Capture, true, 5), None, "the first look is no evidence");
  for _ in 1..NOT_RUNNING_CHECKS {
    assert_eq!(watch.update(Flow::Capture, true, 5), None);
  }
  let issue = watch.update(Flow::Capture, true, 5).unwrap();
  assert_eq!(issue.notify_key(), "not_running:Capture:mic");
  assert_eq!(issue.fixes()[0].1, Fix::SwitchMicSlot("mic".into()), "the other slot is offered first");
  assert_eq!(watch.update(Flow::Capture, false, 5), None, "an idle check takes a strike back");
  assert!(watch.update(Flow::Capture, true, 5).is_some(), "in use again: shown again");
  assert_eq!(watch.update(Flow::Capture, true, 6), None, "a heartbeat clears it");
  for _ in 1..NOT_RUNNING_CHECKS {
    assert_eq!(watch.update(Flow::Capture, true, 6), None, "and the count starts over");
  }
}

#[test]
fn short_idle_gaps_do_not_hide_a_silent_effect() {
  let mut watch = RunWatch::default();
  watch.watch(Some(("out".into(), "OUT".into())));
  watch.update(Flow::Render, true, 0);
  // In use 2 checks, idle 1: one net strike per 3 checks.
  let mut flagged = false;
  for check in 0..(3 * NOT_RUNNING_CHECKS) {
    flagged |= watch.update(Flow::Render, check % 3 != 2, 0).is_some();
  }
  assert!(flagged);
}

#[test]
fn running_effect_or_unlisted_device_is_not_flagged() {
  let mut watch = RunWatch::default();
  watch.watch(Some(("out".into(), "OUT".into())));
  for beat in 0..30 {
    assert_eq!(watch.update(Flow::Render, true, beat), None);
  }
  // Registry no longer lists it (outdated, removed): nothing to watch.
  watch.watch(None);
  for _ in 0..30 {
    assert_eq!(watch.update(Flow::Render, true, 0), None);
  }
  assert_eq!(run_target(Some(&ApoStatus::Outdated), Some("out"), &[dev("out")]), None);
  assert_eq!(run_target(Some(&ApoStatus::Active), Some("out"), &[dev("out")]), Some(("out".into(), "OUT".into())));
}

#[test]
fn another_device_starts_the_count_over() {
  let mut watch = RunWatch::default();
  watch.watch(Some(("usb".into(), "USB".into())));
  for _ in 0..NOT_RUNNING_CHECKS {
    watch.update(Flow::Capture, true, 1);
  }
  watch.watch(Some(("usb".into(), "USB".into())));
  assert!(watch.update(Flow::Capture, true, 1).is_some(), "same device: strikes kept");
  watch.watch(Some(("jack".into(), "JACK".into())));
  assert_eq!(watch.update(Flow::Capture, true, 1), None);
}

fn snap(default_output: &str, outputs: &[&str]) -> Snapshot {
  Snapshot {
    at: Instant::now(),
    outputs: outputs.iter().map(|id| dev(id)).collect(),
    default_output: Some(default_output.into()),
    spatial: SpatialAudioStatus::Unsupported,
    spatial_format: None,
    mics: Vec::new(),
    mic_in_use: None,
    picked_mic: None,
    default_mic: None,
    apo: None,
    out_apo: None,
    output: None,
  }
}

fn dev(id: &str) -> AudioEndpointInfo {
  AudioEndpointInfo { id: id.into(), name: id.to_uppercase(), is_default: false }
}

use super::*;

const MONITOR: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
const SIZE: (i32, i32) = (360, 300);

/// The flyout as `paint` draws it, as 0x00RRGGBB pixels (top-down) of `layout`'s size.
fn render(layout: &Layout, rows: &[Row], outputs: &[AudioEndpointInfo], ui: Interaction, dark: bool) -> Vec<u32> {
  render_with(layout, rows, outputs, ui, dark, &Texts::default())
}

fn render_with(
  layout: &Layout,
  rows: &[Row],
  outputs: &[AudioEndpointInfo],
  ui: Interaction,
  dark: bool,
  texts: &Texts,
) -> Vec<u32> {
  use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GdiFlush, HGDIOBJ, SelectObject,
  };
  let (w, h) = (layout.width(), layout.height());
  let info = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: w,
      biHeight: -h,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };
  let mut bits = std::ptr::null_mut();
  // SAFETY: a memory DC and DIB made and freed here; the pixels are read after `GdiFlush`.
  unsafe {
    let dc = CreateCompatibleDC(None);
    let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
    let old = SelectObject(dc, HGDIOBJ(bmp.0));
    paint::paint(dc, layout, rows, outputs, ui, &palette_for(dark), texts).unwrap();
    let _ = GdiFlush();
    let px = std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize).iter().map(|p| p & 0xFF_FFFF).collect();
    SelectObject(dc, old);
    let _ = DeleteObject(HGDIOBJ(bmp.0));
    let _ = DeleteDC(dc);
    px
  }
}

fn app_row(exe: &str, icon: Option<HICON>, muted: bool) -> Row {
  Row { target: Target::App(exe.into()), name: exe.into(), volume: 0.6, muted, max: 1.0, pid: 0, icon }
}

fn device_row(id: &str, name: &str) -> Row {
  let target = Target::Device(id.into());
  Row { target, name: name.into(), volume: 0.5, muted: false, max: 1.0, pid: 0, icon: None }
}

/// Game 80 %, chat 100 %, media muted, mic 150 % of a 300 % slider.
fn channels() -> Vec<(MixChannel, ChannelLevel)> {
  let l = |volume, muted, max| ChannelLevel { volume, muted, max };
  vec![
    (MixChannel::Game, l(0.8, false, 1.0)),
    (MixChannel::Chat, l(1.0, false, 1.0)),
    (MixChannel::Media, l(0.5, true, 1.0)),
    (MixChannel::Mic, l(1.5, false, 3.0)),
    (MixChannel::Balance, l(0.3, false, 1.0)),
  ]
}

fn outputs() -> Vec<AudioEndpointInfo> {
  let output = |id: &str, name: &str| AudioEndpointInfo { id: id.into(), name: name.into(), is_default: id == "b" };
  vec![output("a", "Speakers (Realtek)"), output("b", "Headphones (Arctis Nova)"), output("c", "LG TV (HDMI)")]
}

/// Pixels inside `r` that differ from the background (the top-left pixel).
fn drawn(px: &[u32], width: i32, r: RECT) -> usize {
  let bg = px.first().copied().unwrap_or(0);
  (r.top..r.bottom)
    .flat_map(|y| (r.left..r.right).map(move |x| (y * width + x) as usize))
    .filter(|&i| px[i] != bg)
    .count()
}

#[test]
fn an_app_icon_lands_in_its_button_with_its_colors() {
  // Windows' own exe, always there, with a colored icon.
  let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
  let layout = Layout::new(1.5, false, 0, 2, false, 10_000);
  let icon = AppIcon::from_exe(&format!(r"{windir}\explorer.exe"), layout.icon_px()).unwrap();
  let rows = [app_row("explorer.exe", Some(icon.0), false), app_row("none.exe", None, false)];
  let px = render(&layout, &rows, &[], Interaction::default(), true);
  let r = layout.icon_rect(0);
  let colored = (r.top..r.bottom)
    .flat_map(|y| (r.left..r.right).map(move |x| (y * layout.width() + x) as usize))
    .filter(|&i| {
      let p = px[i];
      let (r, g, b) = ((p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF);
      r.max(g).max(b) - r.min(g).min(b) > 40
    })
    .count();
  let area = ((r.right - r.left) * (r.bottom - r.top)) as usize;
  assert!(colored > area / 10, "the icon's colors are drawn: {colored} of {area} pixels");
  // The fallback: a drawn shape, not nothing.
  assert!(drawn(&px, layout.width(), layout.icon_rect(1)) > area / 10);
}

#[test]
fn a_running_process_gets_its_exe_icon() {
  // Regression: the `\Device\HarddiskVolumeN\...` path made SHDefExtractIconW fail (E_FAIL), so
  // every app showed the fallback. cmd.exe has an icon and waits on its stdin.
  let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
  let mut child = std::process::Command::new(format!(r"{windir}\System32\cmd.exe"))
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::null())
    .spawn()
    .unwrap();
  let icon = AppIcon::load(child.id(), 24);
  let _ = child.kill();
  let _ = child.wait();
  assert!(icon.is_ok(), "{:?}", icon.err());
}

#[test]
fn an_exe_without_an_icon_resource_gets_the_shells_or_the_stock_icon() {
  use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
  // Regression: audiodg.exe has no icon resource (S_FALSE), so its row showed the placeholder.
  // SAFETY: COM for this test thread, as the service's main thread has it.
  let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
  let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
  let path = format!(r"{windir}\System32\audiodg.exe");
  assert_eq!(AppIcon::from_exe(&path, 30).err().as_deref(), Some("no icon resource"));
  assert!(AppIcon::from_shell(&path, 30).is_ok());
  assert!(AppIcon::stock(30).is_ok());
}

#[test]
fn the_output_in_use_is_marked_and_a_pick_of_another_one_switches() {
  let (outputs, rows) = (outputs(), [device_row("b", "Headphones"), app_row("a.exe", None, false)]);
  // Room for all three over four app rows.
  let layout = Layout::new(1.5, true, 0, 4, false, 10_000).with_list(outputs.len(), 0);
  let px = render(&layout, &rows, &outputs, Interaction::default(), true);
  // The check mark sits in the first button's width of the current output only (on the panel's
  // fill, taken from the row's right end).
  let check = |k| {
    let r = layout.choice_rect(k);
    let fill = px[((r.top + 1) * layout.width() + r.right - 2) as usize];
    (r.top..r.bottom)
      .flat_map(|y| (r.left..r.left + layout.px(36)).map(move |x| (y * layout.width() + x) as usize))
      .filter(|&i| px[i] != fill)
      .count()
  };
  assert!(check(1) > 10 && check(0) == 0 && check(2) == 0, "{} {} {}", check(0), check(1), check(2));
  assert_eq!(pick_output(&outputs, Some("b"), 2), Some(Change::Output("c".into())));
  assert_eq!(pick_output(&outputs, Some("b"), 1), None, "already in use");
  assert_eq!(pick_output(&outputs, Some("b"), 3), None, "gone from the list");
  assert_eq!(pick_output(&outputs, None, 0), Some(Change::Output("a".into())));
}

#[test]
fn tab_and_the_arrows_go_around_the_stops() {
  let stops = [Hit::Slider(1), Hit::Name, Hit::Open];
  assert_eq!(next_stop(&stops, None, false), Some(Hit::Slider(1)));
  assert_eq!(next_stop(&stops, None, true), Some(Hit::Open));
  assert_eq!(next_stop(&stops, Some(Hit::Open), false), Some(Hit::Slider(1)));
  assert_eq!(next_stop(&stops, Some(Hit::Slider(1)), true), Some(Hit::Open));
  assert_eq!(next_stop(&stops, Some(Hit::Choice(0)), false), Some(Hit::Slider(1)), "a stop gone: from the start");
  assert_eq!(next_stop(&[], None, true), None);
}

/// Writes the flyout as drawn for a few apps to `%TEMP%\flyout_render_*.bmp`, to look at.
#[test]
#[ignore = "report: writes a picture for a human"]
fn report_render_flyout() {
  let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
  let brave = format!(r"{local}\BraveSoftware\Brave-Browser\Application\brave.exe");
  let exe = |p: &str| AppIcon::from_exe(p, 36).ok();
  let icons =
    [exe(&brave), exe(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), exe(r"C:\Windows\explorer.exe")];
  let names = ["brave.exe", "chrome.exe", "explorer.exe"];
  let mut rows = vec![device_row("b", "Headphones (Arctis Nova)")];
  rows.extend(channel_rows(Some(channels()), None));
  for (i, n) in names.iter().enumerate() {
    rows.push(app_row(n, icons.get(i).and_then(|i| i.as_ref()).map(|i| i.0), i == 2));
  }
  rows.push(app_row("noicon.exe", None, false));
  let outputs = outputs();
  let issues = sample_issues();
  for (name, dark, choices, shown) in [
    ("dark", true, 0, 0),
    ("light", false, 0, 0),
    ("dark_list", true, 3, 0),
    ("light_list", false, 3, 0),
    ("dark_issue", true, 0, 1),
    ("light_issue", false, 0, 1),
    ("dark_issues", true, 0, 2),
    ("light_issues", false, 0, 2),
  ] {
    let notice = notice(issues.get(..shown).unwrap());
    let other = notice.as_ref().is_some_and(|n| n.other.is_some());
    let layout = Layout::new(1.5, true, 4, 4, false, 10_000)
      .with_effects(1, 10_000)
      .with_issues(shown, other, 10_000)
      .with_list(choices, 0);
    let tip = match shown {
      0 => Hit::Mute(7),
      1 => Hit::Fix,
      _ => Hit::Issue,
    };
    let ui = Interaction { tip: Some(tip), focus: (choices > 0).then_some(Hit::Choice(2)), ..Default::default() };
    let px = render_with(&layout, &rows, &outputs, ui, dark, &Texts { note: None, issue: notice.as_ref() });
    let (w, h) = (layout.width(), layout.height());
    let mut bmp = Vec::new();
    let size = 54 + px.len() as u32 * 4;
    bmp.extend_from_slice(b"BM");
    for v in [size, 0, 54, 40] {
      bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&w.to_le_bytes());
    bmp.extend_from_slice(&(-h).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&[0; 24]);
    for p in &px {
      bmp.extend_from_slice(&(p | 0xFF00_0000).to_le_bytes());
    }
    let path = std::env::temp_dir().join(format!("flyout_render_{name}.bmp"));
    std::fs::write(&path, bmp).unwrap();
    println!("{}", path.display());
  }
}

/// The outdated effect (its fix starts the update), then a mic that is not the default.
fn sample_issues() -> Vec<Issue> {
  use crate::win_audio::apo_install::ApoStatus;
  vec![
    Issue::MicProcessing { status: ApoStatus::Outdated, key: "apo".into() },
    Issue::NotDefaultMic { mic_id: "m".into(), mic_name: "Headset Microphone (Arctis Nova)".into() },
  ]
}

#[test]
fn the_fix_button_hands_over_the_menus_first_fix() {
  let issues = sample_issues();
  // A mic without our effect and spatial sound off: their fixes only show a window.
  let not_here =
    Issue::MicProcessing { status: crate::win_audio::apo_install::ApoStatus::NotOnThisMic, key: "k".into() };
  let spatial = Issue::SpatialOff { device_id: "o".into(), device_name: "Out".into(), format: None };
  for issue in issues.iter().chain([&not_here, &spatial]) {
    let mut f = Flyout::new(HWND::default());
    f.visible = true;
    f.notice = notice(std::slice::from_ref(issue));
    let reply = f.fix(false);
    let menu = issue.fixes().into_iter().next().map(|(_, fix)| fix).unwrap();
    if menu.shows_window() {
      // Shown inside the click, like the gear row; nothing is left for the service loop.
      assert!(reply.hide && !f.visible, "{issue:?}");
      assert_eq!((reply.open, take_fix()), (Some(menu), None));
      continue;
    }
    assert_eq!(reply.open, None);
    assert_eq!(take_fix(), Some(menu.clone()), "the same fix as the tray menu's item");
    assert_eq!(take_fix(), None, "taken once");
    // A fix that asks for administrator keeps the flyout in front for its prompt, and a second
    // press starts nothing; any other hides it.
    assert_eq!((reply.hide, f.visible), (!menu.asks_admin(), menu.asks_admin()), "{issue:?}");
    if menu.asks_admin() {
      assert!(!f.fix(false).hide && take_fix().is_none());
    }
  }
  assert!(Fix::UpdateEffects.asks_admin() && Fix::SwitchMicSlot("m".into()).asks_admin());
  // The block shows the first problem, its count all of them; none without problems.
  set_issues(&issues);
  let (shown, count) = load_notice();
  assert_eq!((shown.map(|n| n.fix), count), (Some(Fix::UpdateEffects), 2), "the update goes to the service loop");
  set_issues(&[]);
  assert_eq!(load_notice(), (None, 0));
}

#[test]
fn a_changed_output_offers_both_switch_back_and_keep() {
  let change = Issue::OutputChanged(crate::health::OutputChange {
    expected_id: "hp".into(),
    expected_name: "Headphones".into(),
    current_id: "tv".into(),
    current_name: "TV (a very long HDMI display name that does not fit)".into(),
  });
  let n = notice(std::slice::from_ref(&change)).unwrap();
  assert_eq!(n.fix, Fix::SwitchOutput("hp".into()));
  assert_eq!(n.other, change.fixes().into_iter().nth(1), "the menu's second item");
  assert_eq!(n.other.as_ref().map(|o| &o.1), Some(&Fix::KeepOutput("tv".into())));
  // The keep button goes to the service loop as the menu's item (it remembers the output).
  let mut f = Flyout::new(HWND::default());
  f.visible = true;
  f.notice = Some(n);
  let reply = f.fix(true);
  assert_eq!((reply.open, take_fix()), (None, Some(Fix::KeepOutput("tv".into()))));
  assert!(reply.hide && !f.visible);
  // A problem with one fix has no second button, and pressing where it would be does nothing.
  let silenced =
    Issue::MicSilenced { why: crate::mic_usage::Silenced::NoMicrophone, apps: "Discord".into(), mic_id: None };
  let one = notice(std::slice::from_ref(&silenced)).unwrap();
  assert_eq!(one.other, None);
  f.notice = Some(one);
  assert_eq!((f.fix(true).open, take_fix()), (None, None));
}

#[test]
fn the_problem_block_is_drawn_with_its_button() {
  let issues = sample_issues();
  let notice = notice(&issues);
  let texts = Texts { note: None, issue: notice.as_ref() };
  let rows = [device_row("b", "Headphones")];
  let layout = Layout::new(1.5, true, 0, 0, false, 10_000).with_issues(2, true, 10_000);
  let px = render_with(&layout, &rows, &[], Interaction::default(), true, &texts);
  let f = layout.fix_rect();
  let area = ((f.right - f.left) * (f.bottom - f.top)) as usize;
  assert!(drawn(&px, layout.width(), f) > area / 2, "the accent button is filled");
  assert!(drawn(&px, layout.width(), layout.other_fix_rect()) > 10, "the second choice is drawn");
  assert!(drawn(&px, layout.width(), layout.more_rect()) > 10, "\"+1 more\" is written");
  // Without the texts (no problem) nothing is drawn there.
  let bare = render(&layout, &rows, &[], Interaction::default(), true);
  assert!(drawn(&bare, layout.width(), layout.more_rect()) == 0);
}

fn icon(x: i32, y: i32) -> RECT {
  RECT { left: x - 12, top: y - 12, right: x + 12, bottom: y + 12 }
}

#[test]
fn the_flyout_sits_by_the_icon_on_every_taskbar_edge() {
  // Bottom taskbar (48 px): above it, centred on the icon but inside the right margin.
  let work = RECT { bottom: 1032, ..MONITOR };
  assert_eq!(place(&icon(1800, 1056), &work, &MONITOR, SIZE, 12), (1920 - 12 - 360, 1032 - 12 - 300));
  assert_eq!(place(&icon(900, 1056), &work, &MONITOR, SIZE, 12), (900 - 180, 720));
  // Top.
  let work = RECT { top: 48, ..MONITOR };
  assert_eq!(place(&icon(1800, 24), &work, &MONITOR, SIZE, 12), (1548, 60));
  // Left: right of it, centred on the icon's height but inside the bottom margin.
  let work = RECT { left: 48, ..MONITOR };
  assert_eq!(place(&icon(24, 1050), &work, &MONITOR, SIZE, 12), (60, 1080 - 12 - 300));
  // Right.
  let work = RECT { right: 1872, ..MONITOR };
  assert_eq!(place(&icon(1896, 500), &work, &MONITOR, SIZE, 12), (1872 - 12 - 360, 350));
}

#[test]
fn an_auto_hidden_taskbar_or_a_second_monitor_still_put_it_by_the_icon() {
  // Work area = monitor: the taskbar shows over it, the flyout goes above the icon.
  assert_eq!(place(&icon(1800, 1056), &MONITOR, &MONITOR, SIZE, 12), (1548, 1044 - 12 - 300));
  // A monitor left of the main one (negative coordinates), taskbar at its bottom.
  let monitor = RECT { left: -2560, top: 0, right: 0, bottom: 1440 };
  let work = RECT { bottom: 1392, ..monitor };
  assert_eq!(place(&icon(-100, 1416), &work, &monitor, SIZE, 18), (-18 - 360, 1392 - 18 - 300));
  // Taller than the screen: kept on it.
  assert_eq!(place(&icon(900, 1056), &RECT { bottom: 1032, ..MONITOR }, &MONITOR, (360, 2000), 12).1, 0);
}

#[test]
fn an_app_shows_its_loudest_session_and_is_muted_only_when_all_are() {
  let sessions = [
    ("Spotify.exe", 0.5, true),
    ("chrome.exe", 0.3, false),
    ("spotify.exe", 0.75, true),
    ("PID: 1234", 1.0, false),
    ("Chrome.exe", 0.6, true),
    ("Discord.exe", f32::NAN, false),
  ];
  let rows = app_rows(sessions.iter().map(|(e, v, m)| (e.to_string(), 1, *v, *m)));
  let got: Vec<_> = rows.iter().map(|r| (r.name.as_str(), r.volume, r.muted)).collect();
  assert_eq!(got, [("chrome", 0.6, false), ("Discord", 1.0, false), ("Spotify", 0.75, true)]);
}

#[test]
fn a_drag_queues_only_its_last_volume_and_keeps_mutes_in_order() {
  let vol = |exe: &str, volume, save| Change::Volume { exe: exe.into(), volume, save };
  let mut queue = Vec::new();
  for change in [
    Change::Mute { exe: "a.exe".into(), muted: false },
    vol("a.exe", 0.2, false),
    vol("a.exe", 0.4, true),
    vol("a.exe", 0.5, false),
    vol("b.exe", 0.9, false),
    vol("a.exe", 0.1, false),
  ] {
    queue_change(&mut queue, change);
  }
  let want = [
    Change::Mute { exe: "a.exe".into(), muted: false },
    vol("a.exe", 0.5, true),
    vol("b.exe", 0.9, false),
    vol("a.exe", 0.1, false),
  ];
  assert_eq!(queue, want);
}

#[test]
fn channel_rows_show_the_mixer_and_send_its_whole_state() {
  let rows = channel_rows(Some(channels()), None);
  let got: Vec<_> = rows.iter().map(|r| (r.target.clone(), r.volume, r.muted, r.max)).collect();
  let ch = |c| Target::Channel(c);
  assert_eq!(
    got,
    [
      (ch(MixChannel::Game), 0.8, false, 1.0),
      (ch(MixChannel::Chat), 1.0, false, 1.0),
      (ch(MixChannel::Media), 0.5, true, 1.0),
      (ch(MixChannel::Mic), 0.5, false, 3.0),
      (ch(MixChannel::Balance), 0.3, false, 1.0),
    ]
  );
  // The balance has nothing to mute.
  assert!(rows.get(3).unwrap().mutes() && !rows.get(4).unwrap().mutes());
  assert!(channel_rows(None, None).is_empty(), "no shared memory: no channel rows");
  // The slider's half of the mic's 300 % is 150 %; mute and volume travel together.
  let mic = rows.get(3).unwrap();
  let want = Change::Channel { channel: MixChannel::Mic, volume: 1.5, muted: false, save: true };
  assert_eq!(channel_change(MixChannel::Mic, mic, true), want);
  // GameEq spans 0..1.5, mutes (A/B toggle), and carries the active profile name in its tooltip.
  let eq_rows = channel_rows(
    Some(vec![(MixChannel::GameEq, ChannelLevel { volume: 1.0, muted: false, max: 1.5 })]),
    Some("The Division 2"),
  );
  let eq_row = eq_rows.first().unwrap();
  assert!(eq_row.mutes());
  assert_eq!(eq_row.name, "Game EQ strength: The Division 2");
  assert!((eq_row.volume - 1.0 / 1.5).abs() < 1e-6);
  assert_eq!(
    channel_change(MixChannel::GameEq, eq_row, true),
    Change::Channel { channel: MixChannel::GameEq, volume: 1.0, muted: false, save: true }
  );
  let mut eq_max = eq_row.clone();
  eq_max.volume = 1.0;
  assert_eq!(
    channel_change(MixChannel::GameEq, &eq_max, false),
    Change::Channel { channel: MixChannel::GameEq, volume: 1.5, muted: false, save: false }
  );
  // A drag of one channel queues its last state; another channel stays its own change.
  let change = |channel, volume, muted, save| Change::Channel { channel, volume, muted, save };
  let mut queue = Vec::new();
  for c in [
    change(MixChannel::Game, 0.5, true, true),
    change(MixChannel::Game, 0.6, false, false),
    change(MixChannel::Chat, 0.3, false, false),
  ] {
    queue_change(&mut queue, c);
  }
  let want = [change(MixChannel::Game, 0.6, false, true), change(MixChannel::Chat, 0.3, false, false)];
  assert_eq!(queue, want);
}

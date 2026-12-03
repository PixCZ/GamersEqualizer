//! The tray flyout: a left click on the tray icon opens the volumes of the default output and of
//! every app with an audio session, like the Windows 11 volume flyout or EarTrumpet.
//!
//! It lives in the service, next to the icon: nothing starts on a click (a new window process
//! takes ~0.4 s before its first frame). A plain Win32 popup drawn by `paint`, made on the first
//! click and then only shown and hidden; hidden it has no timer and draws nothing. While open,
//! `tick` re-reads the list once a second.
//!
//! It shows what Windows has, as its mixer and EarTrumpet do: the endpoint volume of the output and
//! each app's session volume and mute. The device slider sets the endpoint volume. An app's
//! changes go through `take_changes` to the mixer, which owns the sessions: it puts them at the
//! dragged volume and stores the app volume that keeps them there
//! (`ChatMixController::set_app_heard_volume`); mute is the sessions' own Windows mute. A click on
//! the output's name lists the active outputs; a pick goes the same way to
//! `WinAudioSystem::select_output`, what the window's device list does.
//!
//! The channel rows are the window mixer's faders, except the mic's while the voice leveler is on:
//! that one sets the leveler's target loudness (the mic volume stays in the window), and the last one is ChatMix, its balance or, while Automatic ChatMix is on, its
//! strength (no switch here: that stays in the window).
//!
//! Along the edge nearest the tray icon a row opens the main window (what the menu's "Open
//! settings" does); next to it the first setup problem the tray menu lists, with its first fix
//! as a button (`Flyout::fix`). App icons are read once per exe, after the first frame, and kept
//! while the service runs (an exe that gave none is asked again at the next opening).

mod paint;

pub(crate) use paint::glyph_rgba;

use crate::health::{Fix, Issue};
use crate::i18n::tr;
use crate::ui::prefs::{ThemePref, UiPrefs};
use crate::ui::theme::{Palette, palette_for};
use crate::win_audio::AudioEndpointInfo;
use crate::win_audio::chatmix::{ChatMixController, get_endpoint_volume, set_endpoint_mute, set_endpoint_volume};
use crate::win_audio::endpoint_lock::{active_devices, get_endpoint_info};
use crate::win_audio::mmdevice;
use gamersequalizer_common::shm::ShmHeader;
use gamersequalizer_mic_chain::voice_leveler::{MAX_TARGET_DB, MIN_TARGET_DB};
use log::{debug, info, warn};
use paint::{Layout, Notice, Texts};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
  CloseHandle, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, S_FALSE, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
  DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
  BeginPaint, CreateBitmap, DeleteObject, EndPaint, GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST,
  MONITORINFO, MonitorFromPoint, PAINTSTRUCT, ScreenToClient, UpdateWindow,
};
use windows::Win32::Media::Audio::{eConsole, eRender};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::HiDpi::{
  DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
  SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
  GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_DOWN, VK_END,
  VK_ESCAPE, VK_HOME, VK_LEFT, VK_M, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{
  IShellItemImageFactory, SHCreateItemFromParsingName, SHDefExtractIconW, SHGSI_ICONLOCATION, SHGetStockIconInfo,
  SHSTOCKICONINFO, SIID_APPLICATION, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
  CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon, GetCursorPos, GetForegroundWindow, HICON,
  HWND_TOPMOST, ICONINFO, IDC_ARROW, LoadCursorW, RegisterClassExW, SW_HIDE, SWP_SHOWWINDOW, SetForegroundWindow,
  SetWindowPos, ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_CAPTURECHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
  WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR, w};

/// While open: how often the list and the device volume are read again.
const REFRESH: Duration = Duration::from_secs(1);
/// After a change: when Windows' value is read back (the mixer applies it in the same loop pass).
const READ_BACK: Duration = Duration::from_millis(250);
/// How long the pointer rests on an app before its name shows.
const TIP_DELAY: Duration = Duration::from_millis(500);
/// A click on the icon while the flyout is open takes its focus first, which hides it: that same
/// click must not open it again.
const REOPEN_GUARD: Duration = Duration::from_millis(300);
/// One wheel notch or arrow key.
const STEP: f32 = 0.02;
/// Distance from the work area's edge (DIPs), as the Windows flyouts keep it.
const EDGE_MARGIN: i32 = 12;
const CLASS_NAME: PCWSTR = w!("GamersEqualizerFlyout");
const WHEEL_DELTA: f32 = 120.0;
/// winuser.h; the windows crate has it only behind the large `Win32_UI_Controls` feature.
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Target {
  /// An output by endpoint id: its Windows volume.
  Device(String),
  /// An app by exe name (case-insensitive): the volume and mute of its sessions.
  App(String),
  /// One of the mixer's channels, as the window's mixer has it.
  Channel(MixChannel),
}

/// The window mixer's channels besides Master (which is the output's row), and its ChatMix. The
/// service picks which of the mic's and ChatMix's rows show (`daemon::flyout_channels`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixChannel {
  Game,
  Chat,
  Media,
  Mic,
  /// The voice leveler's target loudness, while it is on: the slider spans its range, the icon mutes the mic.
  MicLoudness,
  /// ChatMix's game / chat balance: 0 = all game, 0.5 = even, 1 = all chat. No mute.
  Balance,
  /// Automatic ChatMix's strength, while it is on. No mute.
  DuckStrength,
  /// Active game EQ profile's strength (0..150 %); icon toggles Game EQ on/off.
  GameEq,
}

/// A channel's level as the service has it; `volume` up to `max` (the mic's boost: above 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelLevel {
  pub volume: f32,
  pub muted: bool,
  pub max: f32,
}

/// A change for the service loop to hand to the mixer.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
  /// An app's sessions should play at `volume`; `save`: the end of a change.
  Volume {
    exe: String,
    volume: f32,
    save: bool,
  },
  Mute {
    exe: String,
    muted: bool,
  },
  /// The user picked this output (endpoint id).
  Output(String),
  /// A channel's whole state (`volume` up to its max); `save`: the end of a change.
  Channel {
    channel: MixChannel,
    volume: f32,
    muted: bool,
    save: bool,
  },
}

#[derive(Debug, Clone)]
pub(crate) struct Row {
  pub target: Target,
  pub name: String,
  /// Where the slider is, 0..1 of `max`.
  pub volume: f32,
  pub muted: bool,
  /// What the slider's end is (a channel's: the mic's boost); 1 = 100 %.
  pub max: f32,
  /// One process of the app, for its exe's icon.
  pub pid: u32,
  /// The exe's icon from `Flyout::icons` (which owns it); None: a glyph instead.
  pub icon: Option<HICON>,
}

impl Row {
  /// Its icon is a mute button.
  pub(crate) fn mutes(&self) -> bool {
    !matches!(self.target, Target::Channel(c) if !c.mutes())
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
  Mute(usize),
  Slider(usize),
  /// The output's name: opens and closes the list of outputs.
  Name,
  /// An output in that list.
  Choice(usize),
  /// The "Open settings" row (the main window).
  Open,
  /// The setup problem's text (its tip only), its fix button, its second choice ("Keep ...",
  /// "Ignore"), its "+N more" (the main window).
  Issue,
  Fix,
  OtherFix,
  More,
}

/// Pointer and keyboard state the drawing shows.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Interaction {
  pub hover: Option<Hit>,
  pub drag: Option<usize>,
  /// One of `Layout::stops`; a row's is its `Hit::Slider`.
  pub focus: Option<Hit>,
  /// What shows a tip: a row's `Mute` / `Slider` (the app's name), `Issue`, `Fix` or `OtherFix`.
  pub tip: Option<Hit>,
}

/// An exe's icon, destroyed with it.
struct AppIcon(HICON);

/// Where the taskbar is on the flyout's monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
  Bottom,
  Top,
  Left,
  Right,
}

struct Flyout {
  hwnd: HWND,
  rows: Vec<Row>,
  layout: Layout,
  ui: Interaction,
  palette: Palette,
  dark: bool,
  /// The icon (or the cursor) it opened at, for a new layout while open.
  anchor: RECT,
  visible: bool,
  /// The foreground window right after showing: when another one takes over, the flyout closes
  /// (also when Windows refused it the foreground, so no deactivation will come).
  foreground: HWND,
  hidden_at: Option<Instant>,
  refreshed_at: Instant,
  tracking_leave: bool,
  paint_failed: bool,
  /// Since when `ui.hover` is what it is (the name tip waits `TIP_DELAY`).
  hovered_at: Instant,
  /// Icons by lowercase exe name, at `icon_px`. An exe that gave none is not kept (its process may
  /// just have ended): the next opening asks again.
  icons: HashMap<String, AppIcon>,
  icon_px: i32,
  /// What the open list of outputs lists (empty while it is closed).
  outputs: Vec<AudioEndpointInfo>,
  /// The first setup problem shown (`layout.issues()` counts them all).
  notice: Option<Notice>,
  /// The fix button was pressed for a fix that asks for administrator: the flyout stays open for
  /// its prompt (`fix`) and the button answers no second press.
  fix_sent: bool,
}

/// What a message handler leaves to do once the state is released (these calls send messages
/// back to the window, or to another one).
struct Reply {
  result: LRESULT,
  hide: bool,
  /// A fix that only shows a window (the main one, a settings page), run after hiding.
  open: Option<Fix>,
}

impl Reply {
  fn done() -> Self {
    Self { result: LRESULT(0), hide: false, open: None }
  }

  fn hide() -> Self {
    Self { hide: true, ..Self::done() }
  }

  /// The main window.
  fn open() -> Self {
    Self::show(Fix::OpenWindow)
  }

  fn show(fix: Fix) -> Self {
    Self { hide: true, open: Some(fix), ..Self::done() }
  }
}

/// Restores the thread's DPI awareness on drop.
struct PerMonitorDpi(DPI_AWARENESS_CONTEXT);

thread_local! {
  /// The service loop's thread owns the window; its messages come through `pump_messages`.
  static FLYOUT: RefCell<Option<Flyout>> = const { RefCell::new(None) };
  static CHANGES: RefCell<Vec<Change>> = const { RefCell::new(Vec::new()) };
  /// The mixer as the service loop last handed it (`set_mixer`).
  static MIXER: RefCell<Mixer> = const { RefCell::new(Mixer { master: None, channels: None, game_eq_profile: None }) };
  /// The tray's setup problems (`set_issues`) and the fix its button picked (`take_fix`).
  static ISSUES: RefCell<Vec<Issue>> = const { RefCell::new(Vec::new()) };
  static FIX: RefCell<Option<Fix>> = const { RefCell::new(None) };
}

/// The window mixer's Master output (the device behind a virtual default) and channel levels.
struct Mixer {
  master: Option<String>,
  channels: Option<Vec<(MixChannel, ChannelLevel)>>,
  game_eq_profile: Option<String>,
}

/// The left click on the tray icon: opens the flyout, or closes it when it is open.
/// `icon_rect`: the icon's position (asked for per-monitor aware); `prefs_dir`: the theme choice.
pub fn toggle(icon_rect: impl FnOnce() -> Option<tray_icon::Rect>, prefs_dir: &Path) -> Result<(), String> {
  let (visible, hidden_at, hwnd) = with(|f| (f.visible, f.hidden_at, Some(f.hwnd))).unwrap_or((false, None, None));
  if visible {
    if let Some(hwnd) = hwnd {
      with(Flyout::close);
      hide_window(hwnd);
    }
    return Ok(());
  }
  if hidden_at.is_some_and(|t| t.elapsed() < REOPEN_GUARD) {
    return Ok(());
  }
  let _dpi = PerMonitorDpi::enter();
  // Every opening starts with the list of outputs closed.
  with(|f| {
    f.outputs.clear();
    f.layout = f.layout.with_list(0, 0);
  });
  let anchor = icon_rect().map(icon_to_rect).or_else(cursor_rect).ok_or("no position for the flyout")?;
  show(anchor, dark_theme(prefs_dir))
}

/// Open now (the service loop then waits on window messages, not a plain sleep).
pub fn is_open() -> bool {
  with(|f| f.visible).unwrap_or(false)
}

/// From each service-loop pass: the output the window's Master slider sets (None: the Windows
/// default), the channel rows in their order (None: no channel rows, no shared memory), and the
/// active game EQ profile name for the `GameEq` row tooltip.
pub fn set_mixer(
  master: Option<&str>,
  channels: Option<Vec<(MixChannel, ChannelLevel)>>,
  game_eq_profile: Option<&str>,
) {
  MIXER.with(|m| {
    if let Ok(mut m) = m.try_borrow_mut() {
      if m.master.as_deref() != master {
        m.master = master.map(str::to_string);
      }
      if m.game_eq_profile.as_deref() != game_eq_profile {
        m.game_eq_profile = game_eq_profile.map(str::to_string);
      }
      m.channels = channels;
    }
  });
}

/// The tray's new list of setup problems; an open flyout shows it on its next refresh.
pub fn set_issues(issues: &[Issue]) {
  ISSUES.with(|i| {
    if let Ok(mut i) = i.try_borrow_mut() {
      *i = issues.to_vec();
    }
  });
  with(|f| {
    if f.visible {
      f.read_back_soon();
    }
  });
}

/// The fix the flyout's button picked, for the service loop to apply as the menu's.
pub fn take_fix() -> Option<Fix> {
  FIX.with(|q| q.try_borrow_mut().ok()?.take())
}

/// The first problem's short form and how many there are (0: no block).
fn load_notice() -> (Option<Notice>, usize) {
  let (notice, count) = ISSUES.with(|i| i.try_borrow().map(|i| (notice(&i), i.len())).unwrap_or((None, 0)));
  let count = if notice.is_some() { count } else { 0 };
  (notice, count)
}

/// Every issue has a fix today; one without would show no block rather than a dead button.
fn notice(issues: &[Issue]) -> Option<Notice> {
  let issue = issues.first()?;
  let (button, label, fix) = issue.first_fix()?;
  // Only the output change shows its second choice ("Keep"): people who use the new output on
  // purpose are otherwise only offered to go back. Other issues keep their one button here.
  let other = issue.fixes().into_iter().nth(1).filter(|_| matches!(issue, Issue::OutputChanged(_)));
  Some(Notice { short: issue.short_title(), title: issue.title(), button, label, fix, other })
}

/// The changes since the last call, oldest first.
pub fn take_changes() -> Vec<Change> {
  CHANGES.with(|q| q.try_borrow_mut().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default())
}

/// One service-loop pass: while open, close when another window took the foreground, and read
/// the list again every `REFRESH` (a new or gone app gets a new layout).
pub fn tick() {
  enum Next {
    Nothing,
    Hide(HWND),
    Relayout(RECT, bool),
  }
  let next = with(|f| {
    if !f.visible {
      return Next::Nothing;
    }
    // SAFETY: no arguments; the handle is only compared.
    let foreground = unsafe { GetForegroundWindow() };
    if foreground != f.hwnd && foreground != f.foreground {
      f.close();
      return Next::Hide(f.hwnd);
    }
    // A tip once the pointer rests on an app's row or the problem (a tooltip's delay).
    if let Some(hit @ (Hit::Mute(_) | Hit::Slider(_) | Hit::Issue | Hit::Fix | Hit::OtherFix)) = f.ui.hover
      && f.ui.drag.is_none()
      && f.ui.tip != Some(hit)
      && f.hovered_at.elapsed() >= TIP_DELAY
    {
      f.ui.tip = Some(hit);
      f.invalidate();
    }
    if f.ui.drag.is_some() || f.refreshed_at.elapsed() < REFRESH {
      return Next::Nothing;
    }
    f.refreshed_at = Instant::now();
    let mut rows = load_rows();
    let same = rows.len() == f.rows.len() && rows.iter().zip(&f.rows).all(|(a, b)| a.target == b.target);
    let (notice, issues) = load_notice();
    if !same || issues != f.layout.issues() || notice != f.notice {
      return Next::Relayout(f.anchor, f.dark);
    }
    // An output plugged in or out while its list is open: the panel changes, the window does not.
    if f.layout.list_open() {
      f.outputs = load_outputs();
      f.layout = f.layout.with_list(f.outputs.len(), f.layout.list_first());
    }
    f.attach_icons(&mut rows);
    f.rows = rows;
    f.invalidate();
    Next::Nothing
  })
  .unwrap_or(Next::Nothing);
  match next {
    Next::Nothing => {}
    Next::Hide(hwnd) => hide_window(hwnd),
    Next::Relayout(anchor, dark) => {
      let _dpi = PerMonitorDpi::enter();
      if let Err(e) = show(anchor, dark) {
        warn!("[Flyout] {e}");
      }
    }
  }
}

/// Lays the flyout out for `anchor` and shows it in front.
fn show(anchor: RECT, dark: bool) -> Result<(), String> {
  let started = Instant::now();
  let hwnd = match with(|f| f.hwnd) {
    Some(h) => h,
    None => create()?,
  };
  let mut rows = load_rows();
  let (work, monitor, dpi) = monitor_of(&anchor)?;
  let scale = dpi as f32 / 96.0;
  let margin = (EDGE_MARGIN as f32 * scale).round() as i32;
  let apps = rows.iter().filter(|r| matches!(r.target, Target::App(_))).count();
  let channels = rows.iter().filter(|r| matches!(r.target, Target::Channel(c) if !c.is_mix_or_eq())).count();
  let effects = rows.iter().filter(|r| matches!(r.target, Target::Channel(c) if c.is_mix_or_eq())).count();
  let device = rows.first().is_some_and(|r| matches!(r.target, Target::Device(_)));
  let open_top = taskbar_edge(&anchor, &work, &monitor) == Edge::Top;
  // A new layout while the list is open (an app came or went) keeps it open where it was.
  let list_first = with(|f| f.layout.list_open().then_some(f.layout.list_first())).flatten();
  let outputs = if list_first.is_some() { load_outputs() } else { Vec::new() };
  let max_h = work.bottom - work.top - 2 * margin;
  let (notice, issues) = load_notice();
  let other_fix = notice.as_ref().is_some_and(|n| n.other.is_some());
  let layout = Layout::new(scale, device, channels, apps, open_top, max_h)
    .with_effects(effects, max_h)
    .with_issues(issues, other_fix, max_h)
    .with_list(outputs.len(), list_first.unwrap_or(0));
  let (w, h) = (layout.width(), layout.height());
  let (x, y) = place(&anchor, &work, &monitor, (w, h), margin);
  let count = rows.len();
  with(|f| {
    if f.icon_px != layout.icon_px() {
      // Another DPI: icons at the new size.
      f.icons.clear();
      f.icon_px = layout.icon_px();
    }
    f.attach_icons(&mut rows);
    f.rows = rows;
    f.outputs = outputs;
    f.layout = layout;
    // Another problem's button answers again.
    if f.notice != notice {
      f.fix_sent = false;
    }
    f.notice = notice;
    f.palette = palette_for(dark);
    f.dark = dark;
    f.anchor = anchor;
    // A new layout while open keeps a read-back that is due (`pick`).
    if !std::mem::replace(&mut f.visible, true) {
      f.refreshed_at = Instant::now();
      f.fix_sent = false;
    }
    f.tracking_leave = false;
    f.ui.hover = None;
    f.ui.drag = None;
  })
  .ok_or("the flyout state is busy")?;
  let dark_frame = BOOL::from(dark);
  // SAFETY: plain window calls on the flyout's own handle; `dark_frame` is a local read during the
  // call. A failure leaves the window hidden or behind, never invalid.
  unsafe {
    let _ = DwmSetWindowAttribute(
      hwnd,
      DWMWA_USE_IMMERSIVE_DARK_MODE,
      (&raw const dark_frame).cast(),
      size_of::<BOOL>() as u32,
    );
    SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW).map_err(|e| format!("SetWindowPos: {e}"))?;
    // The tray click lets this process take the foreground; then focus loss and Esc close it.
    let _ = SetForegroundWindow(hwnd);
    let _ = InvalidateRect(Some(hwnd), None, false);
    // The first frame now, not on the next pass of the service loop.
    let _ = UpdateWindow(hwnd);
  }
  // SAFETY: no arguments; the handle is only stored for comparison.
  let foreground = unsafe { GetForegroundWindow() };
  with(|f| f.foreground = foreground);
  debug!("[Flyout] shown in {} ms ({count} rows, {dpi} dpi)", started.elapsed().as_millis());
  // Icons of apps not seen before: after the first frame, so opening never waits for them.
  with(Flyout::load_missing_icons);
  Ok(())
}

fn create() -> Result<HWND, String> {
  // SAFETY: the class and window use static strings and this module's window procedure; the
  // handle is owned by this thread's `FLYOUT` for the life of the service.
  let hwnd = unsafe {
    let instance = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
    let class = WNDCLASSEXW {
      cbSize: size_of::<WNDCLASSEXW>() as u32,
      lpfnWndProc: Some(wndproc),
      hInstance: instance.into(),
      hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
      lpszClassName: CLASS_NAME,
      ..Default::default()
    };
    // 0 also when a failed earlier attempt registered it already; the window creation then tells.
    RegisterClassExW(&class);
    // Tool window: no taskbar button, no Alt+Tab entry.
    let hwnd = CreateWindowExW(
      WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
      CLASS_NAME,
      &HSTRING::from(tr("App volumes")),
      WS_POPUP,
      0,
      0,
      0,
      0,
      None,
      None,
      Some(instance.into()),
      None,
    )
    .map_err(|e| format!("CreateWindowExW: {e}"))?;
    // Windows 11: rounded corners with the system's border and shadow; Windows 10 ignores it.
    let round = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(
      hwnd,
      DWMWA_WINDOW_CORNER_PREFERENCE,
      (&raw const round).cast(),
      size_of_val(&round) as u32,
    );
    hwnd
  };
  let stored = FLYOUT.with(|cell| {
    let mut slot = cell.try_borrow_mut().ok()?;
    *slot = Some(Flyout::new(hwnd));
    Some(())
  });
  stored.ok_or("the flyout state is busy")?;
  info!("[Flyout] window created");
  Ok(hwnd)
}

/// The default output first, the mixer's channels, then one row per app with a session (sorted by
/// name).
fn load_rows() -> Vec<Row> {
  let mut rows = Vec::new();
  let (master, channels, game_eq_profile) = MIXER.with(|m| {
    m.try_borrow()
      .map(|m| (m.master.clone(), m.channels.clone(), m.game_eq_profile.clone()))
      .unwrap_or((None, None, None))
  });
  if let Some((id, name)) = master_output(master.as_deref()) {
    let (volume, muted) = get_endpoint_volume(&id).unwrap_or((1.0, false));
    rows.push(Row { target: Target::Device(id), name, volume, muted, max: 1.0, pid: 0, icon: None });
  }
  rows.extend(channel_rows(channels, game_eq_profile.as_deref()));
  let sessions =
    ChatMixController::list_active_sessions().into_iter().map(|s| (s.exe_name, s.pid, s.volume, s.is_muted));
  rows.extend(app_rows(sessions));
  rows
}

/// One row per exe (an app often has several sessions and processes), sorted: the loudest of its
/// sessions, muted only when all of them are. Names that are no exe (a process Windows would not
/// name: "PID: 1234") are left out.
fn app_rows(sessions: impl Iterator<Item = (String, u32, f32, bool)>) -> Vec<Row> {
  let mut sessions: Vec<_> = sessions.filter(|(exe, ..)| exe.to_ascii_lowercase().ends_with(".exe")).collect();
  sessions.sort_by_key(|(exe, ..)| exe.to_ascii_lowercase());
  let mut rows: Vec<Row> = Vec::new();
  for (exe, pid, volume, muted) in sessions {
    let volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 1.0 };
    if let Some(last) = rows.last_mut()
      && matches!(&last.target, Target::App(e) if e.eq_ignore_ascii_case(&exe))
    {
      last.volume = last.volume.max(volume);
      last.muted &= muted;
      continue;
    }
    let name = exe.get(..exe.len().saturating_sub(4)).unwrap_or(&exe).to_string();
    rows.push(Row { target: Target::App(exe), name, volume, muted, max: 1.0, pid, icon: None });
  }
  rows
}

/// The service's channel rows, the slider's end at each one's max.
fn channel_rows(levels: Option<Vec<(MixChannel, ChannelLevel)>>, game_eq_profile: Option<&str>) -> Vec<Row> {
  levels
    .into_iter()
    .flatten()
    .map(|(channel, l)| {
      let max = if l.max.is_finite() && l.max > 0.0 { l.max } else { 1.0 };
      let volume = if l.volume.is_finite() { (l.volume / max).clamp(0.0, 1.0) } else { 1.0 };
      let name = match (channel, game_eq_profile) {
        (MixChannel::GameEq, Some(profile)) => crate::i18n::trf("Game EQ strength: {}", &[&tr(profile)]),
        _ => channel.name().to_string(),
      };
      Row { target: Target::Channel(channel), name, volume, muted: l.muted, max, pid: 0, icon: None }
    })
    .collect()
}

/// The leveler's target (dBFS) at slider position `slider` (0..1 over its range).
pub(crate) fn loudness_db(slider: f32) -> f32 {
  MIN_TARGET_DB + slider.clamp(0.0, 1.0) * (MAX_TARGET_DB - MIN_TARGET_DB)
}

/// The slider position (0..1) of the leveler's target `db`.
pub(crate) fn loudness_slider(db: f32) -> f32 {
  ((db - MIN_TARGET_DB) / (MAX_TARGET_DB - MIN_TARGET_DB)).clamp(0.0, 1.0)
}

/// The leveler's target from this row's slider or the mixer's mic fader, in whole dB: a wheel notch
/// moves it less than the label's precision and the Mic page's slider steps 1 dB too.
pub(crate) fn set_leveler_target(h: &ShmHeader, slider: f32) {
  let db = loudness_db(slider).round();
  h.mic_leveler_target_db_x10.store((db * 10.0) as i32, Ordering::Relaxed);
}

/// ChatMix's balance (-1 = all game .. 1 = all chat) at slider position `slider` (0..1).
pub(crate) fn balance_value(slider: f32) -> f32 {
  slider * 2.0 - 1.0
}

/// The slider position (0..1) of ChatMix's balance `balance`.
pub(crate) fn balance_slider(balance: f32) -> f32 {
  (balance + 1.0) / 2.0
}

impl MixChannel {
  pub(crate) fn name(self) -> &'static str {
    match self {
      Self::Game => tr("Game"),
      Self::Chat => tr("Chat"),
      Self::Media => tr("Media"),
      Self::Mic => tr("Mic"),
      Self::MicLoudness => tr("Mic loudness (voice leveler)"),
      Self::Balance => tr("ChatMix: game / chat balance"),
      Self::DuckStrength => tr("Automatic ChatMix strength"),
      Self::GameEq => tr("Game EQ strength"),
    }
  }

  /// Balance and strength have nothing to mute: their icon is no button.
  pub(crate) fn mutes(self) -> bool {
    !matches!(self, Self::Balance | Self::DuckStrength)
  }

  /// Shown in the separate "Mix & EQ" group instead of the per-channel volumes group.
  pub(crate) fn is_mix_or_eq(self) -> bool {
    matches!(self, Self::Balance | Self::DuckStrength | Self::GameEq)
  }

  /// The window mixer's icon and color for it.
  pub(crate) fn look(self) -> (crate::ui::theme::Icon, egui::Color32) {
    use crate::ui::tab_eq::LAYER_COLOR;
    use crate::ui::tab_mixer::{CHAT_COLOR, GAME_COLOR, MEDIA_COLOR, MIC_COLOR};
    use crate::ui::theme::icons;
    match self {
      Self::Game => (icons::GAME, GAME_COLOR),
      Self::Chat => (icons::CHAT, CHAT_COLOR),
      Self::Media => (icons::MEDIA, MEDIA_COLOR),
      Self::Mic | Self::MicLoudness => (icons::MIC, MIC_COLOR),
      // Its slider fills from the middle in the color of the side it favors (`paint::draw_shapes`).
      Self::Balance | Self::DuckStrength => (icons::CHATMIX, CHAT_COLOR),
      Self::GameEq => (icons::EQUALIZER, LAYER_COLOR),
    }
  }
}

/// The window's Master output (as the window's own slider; with a virtual default such as Sonar
/// the device behind it), else the Windows default.
fn master_output(master: Option<&str>) -> Option<(String, String)> {
  let device =
    master.and_then(|id| mmdevice::device(id).ok()).or_else(|| mmdevice::default_device(eRender, eConsole).ok())?;
  // SAFETY: a live device from the enumerator; `get_endpoint_info` frees the strings it reads.
  let info = unsafe { get_endpoint_info(&device, "") }.ok()?;
  Some((info.id, info.name))
}

/// The active outputs, as the window's output list has them.
fn load_outputs() -> Vec<AudioEndpointInfo> {
  match mmdevice::enumerator() {
    Ok(enumerator) => active_devices(&enumerator, eRender),
    Err(e) => {
      warn!("[Flyout] no list of outputs: {e}");
      Vec::new()
    }
  }
}

/// The change a pick of output `k` makes; None for the one in use or one no longer listed.
fn pick_output(outputs: &[AudioEndpointInfo], current: Option<&str>, k: usize) -> Option<Change> {
  outputs.get(k).filter(|o| Some(o.id.as_str()) != current).map(|o| Change::Output(o.id.clone()))
}

/// Top-left corner of a `size` flyout next to `anchor` (the icon), inside the monitor: along the
/// taskbar's edge, `margin` off the work area (an auto-hidden taskbar: off the icon).
fn place(anchor: &RECT, work: &RECT, monitor: &RECT, (w, h): (i32, i32), margin: i32) -> (i32, i32) {
  let edge = taskbar_edge(anchor, work, monitor);
  let center = ((anchor.left + anchor.right) / 2, (anchor.top + anchor.bottom) / 2);
  let along_x = (center.0 - w / 2).min(work.right - margin - w).max(work.left + margin);
  let along_y = (center.1 - h / 2).min(work.bottom - margin - h).max(work.top + margin);
  let (x, y) = match edge {
    Edge::Bottom => (along_x, work.bottom.min(anchor.top) - margin - h),
    Edge::Top => (along_x, work.top.max(anchor.bottom) + margin),
    Edge::Left => (work.left.max(anchor.right) + margin, along_y),
    Edge::Right => (work.right.min(anchor.left) - margin - w, along_y),
  };
  // Never off the monitor, whatever the taskbar does.
  (x.min(monitor.right - w).max(monitor.left), y.min(monitor.bottom - h).max(monitor.top))
}

/// The side the work area leaves free; with an auto-hidden taskbar the monitor edge nearest to
/// the icon.
fn taskbar_edge(anchor: &RECT, work: &RECT, monitor: &RECT) -> Edge {
  if work.bottom < monitor.bottom {
    return Edge::Bottom;
  }
  if work.top > monitor.top {
    return Edge::Top;
  }
  if work.left > monitor.left {
    return Edge::Left;
  }
  if work.right < monitor.right {
    return Edge::Right;
  }
  let (cx, cy) = ((anchor.left + anchor.right) / 2, (anchor.top + anchor.bottom) / 2);
  let gaps = [
    (monitor.bottom - cy, Edge::Bottom),
    (cy - monitor.top, Edge::Top),
    (cx - monitor.left, Edge::Left),
    (monitor.right - cx, Edge::Right),
  ];
  gaps.iter().min_by_key(|(gap, _)| *gap).map_or(Edge::Bottom, |(_, e)| *e)
}

/// (work area, monitor, DPI) of the monitor with `anchor` on it.
fn monitor_of(anchor: &RECT) -> Result<(RECT, RECT, u32), String> {
  let center = POINT { x: (anchor.left + anchor.right) / 2, y: (anchor.top + anchor.bottom) / 2 };
  let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
  let (mut dpi_x, mut dpi_y) = (96, 96);
  // SAFETY: `info` and the DPI values are locals the calls fill; the monitor handle needs no release.
  unsafe {
    let monitor = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
      return Err("GetMonitorInfoW failed".into());
    }
    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
  }
  Ok((info.rcWork, info.rcMonitor, dpi_x.max(48)))
}

fn icon_to_rect(r: tray_icon::Rect) -> RECT {
  let (left, top) = (r.position.x.round() as i32, r.position.y.round() as i32);
  RECT { left, top, right: left + r.size.width as i32, bottom: top + r.size.height as i32 }
}

fn cursor_rect() -> Option<RECT> {
  let mut p = POINT::default();
  // SAFETY: `p` is a local the call fills.
  unsafe { GetCursorPos(&mut p) }.ok()?;
  Some(RECT { left: p.x, top: p.y, right: p.x, bottom: p.y })
}

/// Dark unless the user picked light, or Windows is in light mode.
fn dark_theme(prefs_dir: &Path) -> bool {
  match UiPrefs::load_or_default(prefs_dir).theme {
    ThemePref::Dark => true,
    ThemePref::Light => false,
    ThemePref::System => !windows_light_theme(),
  }
}

fn windows_light_theme() -> bool {
  let key = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
  // Missing: Windows' default, light.
  crate::registry::dword_value(HKEY_CURRENT_USER, key, "AppsUseLightTheme") != Some(0)
}

fn hide_window(hwnd: HWND) {
  // SAFETY: the flyout's own handle; hiding an already hidden window does nothing.
  unsafe {
    let _ = ShowWindow(hwnd, SW_HIDE);
  }
}

/// Runs `f` on the flyout's state; None when there is none yet or it is in use (a message sent
/// back while a handler runs, which then gets Windows' default handling).
fn with<R>(f: impl FnOnce(&mut Flyout) -> R) -> Option<R> {
  FLYOUT.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
  let reply = with(|f| if f.hwnd == hwnd { f.on_message(msg, wparam, lparam) } else { None }).flatten();
  match reply {
    Some(Reply { result, hide, open }) => {
      if hide {
        hide_window(hwnd);
      }
      if let Some(fix) = open {
        crate::health::show_window(&fix);
      }
      result
    }
    // SAFETY: the arguments Windows passed to this window procedure, handed on unchanged.
    None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
  }
}

impl Flyout {
  fn new(hwnd: HWND) -> Self {
    Self {
      hwnd,
      rows: Vec::new(),
      layout: Layout::default(),
      ui: Interaction::default(),
      palette: palette_for(true),
      dark: true,
      anchor: RECT::default(),
      visible: false,
      foreground: HWND::default(),
      hidden_at: None,
      refreshed_at: Instant::now(),
      tracking_leave: false,
      paint_failed: false,
      hovered_at: Instant::now(),
      icons: HashMap::new(),
      icon_px: 0,
      outputs: Vec::new(),
      notice: None,
      fix_sent: false,
    }
  }

  fn attach_icons(&self, rows: &mut [Row]) {
    for row in rows {
      if let Target::App(exe) = &row.target {
        row.icon = self.icons.get(&exe.to_ascii_lowercase()).map(|i| i.0);
      }
    }
  }

  fn load_missing_icons(&mut self) {
    let mut loaded = false;
    for row in &mut self.rows {
      let Target::App(exe) = &row.target else { continue };
      let key = exe.to_ascii_lowercase();
      if self.icons.contains_key(&key) {
        continue;
      }
      match AppIcon::load(row.pid, self.icon_px) {
        Ok(icon) => {
          row.icon = Some(icon.0);
          self.icons.insert(key, icon);
          loaded = true;
        }
        Err(e) => debug!("[Flyout] {exe}: no icon ({e})"),
      }
    }
    if loaded {
      self.invalidate();
    }
  }

  /// Marks it hidden (the caller hides the window); a drag in progress is saved.
  fn close(&mut self) {
    if let Some(i) = self.ui.drag.take() {
      self.save(i);
    }
    self.visible = false;
    self.hidden_at = Some(Instant::now());
  }

  fn on_message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<Reply> {
    let done = Some(Reply::done());
    let (x, y) = (i32::from(lparam.0 as u16 as i16), i32::from((lparam.0 >> 16) as u16 as i16));
    match msg {
      WM_PAINT => {
        self.paint();
        done
      }
      // Everything is painted, nothing to erase (no flicker).
      WM_ERASEBKGND => Some(Reply { result: LRESULT(1), ..Reply::done() }),
      WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
        self.close();
        Some(Reply::hide())
      }
      WM_MOUSEMOVE => {
        self.track_leave();
        match self.ui.drag {
          Some(i) => {
            let volume = self.layout.value_at(i, x);
            // The pointer moved inside the same percent: nothing new to set.
            if self.rows.get(i).is_some_and(|r| r.muted || r.volume != volume) {
              self.set_volume(i, volume, false);
            }
          }
          None => self.set_hover(self.layout.hit(x, y)),
        }
        done
      }
      WM_MOUSELEAVE => {
        self.tracking_leave = false;
        self.set_hover(None);
        done
      }
      WM_LBUTTONDOWN => {
        self.ui.tip = None;
        let hit = self.layout.hit(x, y);
        // With the list open a click anywhere but on it only closes it.
        if self.layout.list_open() && !matches!(hit, Some(Hit::Choice(_))) {
          self.close_list();
          return done;
        }
        match hit {
          Some(Hit::Open | Hit::More) => {
            self.close();
            return Some(Reply::open());
          }
          Some(Hit::Fix) => return Some(self.fix(false)),
          Some(Hit::OtherFix) => return Some(self.fix(true)),
          Some(Hit::Issue) => {}
          Some(Hit::Name) => self.open_list(false),
          Some(Hit::Choice(k)) => self.pick(k),
          Some(Hit::Mute(i)) => {
            self.ui.focus = Some(Hit::Slider(i));
            self.toggle_mute(i);
          }
          Some(Hit::Slider(i)) => {
            self.ui.focus = Some(Hit::Slider(i));
            self.ui.drag = Some(i);
            // SAFETY: the flyout's own handle.
            unsafe { SetCapture(self.hwnd) };
            self.set_volume(i, self.layout.value_at(i, x), false);
          }
          None => {}
        }
        done
      }
      WM_LBUTTONUP => {
        if let Some(i) = self.ui.drag.take() {
          self.save(i);
          self.invalidate();
          // SAFETY: no arguments; releases this thread's capture.
          let _ = unsafe { ReleaseCapture() };
        }
        done
      }
      WM_CAPTURECHANGED => {
        if let Some(i) = self.ui.drag.take() {
          self.save(i);
          self.invalidate();
        }
        done
      }
      WM_MOUSEWHEEL => {
        let notches = f32::from((wparam.0 >> 16) as u16 as i16) / WHEEL_DELTA;
        let mut p = POINT { x, y };
        // SAFETY: the flyout's own handle and a local point (wheel positions are screen coordinates).
        let _ = unsafe { ScreenToClient(self.hwnd, &mut p) };
        if self.layout.in_list(p.x, p.y) {
          let first = self.layout.list_first() as f32 - notches.round();
          self.layout = self.layout.with_list(self.outputs.len(), first.max(0.0) as usize);
          self.set_hover(self.layout.hit(p.x, p.y));
          self.invalidate();
        } else if let Some(i) = self.layout.row_at(p.y) {
          self.step(i, notches * STEP);
        }
        done
      }
      WM_KEYDOWN => self.on_key(VIRTUAL_KEY(wparam.0 as u16)),
      _ => None,
    }
  }

  fn on_key(&mut self, key: VIRTUAL_KEY) -> Option<Reply> {
    let stops = self.layout.stops();
    // A stop gone with a new layout (the list closed) counts as none.
    let focus = self.ui.focus.filter(|f| stops.contains(f));
    let enter = key == VK_RETURN || key == VK_SPACE;
    match (key, focus) {
      (VK_ESCAPE, _) if self.layout.list_open() => {
        self.close_list();
        self.ui.focus = Some(Hit::Name);
      }
      (VK_ESCAPE, _) => {
        self.close();
        return Some(Reply::hide());
      }
      (_, Some(Hit::Open | Hit::More)) if enter => {
        self.close();
        return Some(Reply::open());
      }
      (_, Some(Hit::Fix)) if enter => return Some(self.fix(false)),
      (_, Some(Hit::OtherFix)) if enter => return Some(self.fix(true)),
      (_, Some(Hit::Name)) if enter => self.open_list(true),
      (_, Some(Hit::Choice(k))) if enter => self.pick(k),
      (VK_DOWN | VK_TAB | VK_UP, _) => {
        // SAFETY: reads this thread's key state as of the message being handled.
        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
        self.ui.focus = next_stop(&stops, focus, key == VK_UP || (key == VK_TAB && shift));
        self.ui.tip = self.ui.focus.filter(|f| matches!(f, Hit::Slider(_) | Hit::Fix | Hit::OtherFix));
        if let Some(Hit::Choice(k)) = self.ui.focus {
          self.layout = self.layout.scrolled_to(k);
        }
      }
      (VK_RIGHT | VK_LEFT, Some(Hit::Slider(i))) => {
        let sign = if key == VK_RIGHT { 1.0 } else { -1.0 };
        self.step(i, sign * STEP);
      }
      (VK_HOME | VK_END, Some(Hit::Slider(i))) => self.set_volume(i, if key == VK_END { 1.0 } else { 0.0 }, true),
      (VK_SPACE | VK_M, Some(Hit::Slider(i))) => self.toggle_mute(i),
      _ => return None,
    }
    self.invalidate();
    Some(Reply::done())
  }

  /// Opens the list of outputs over the other groups (the window keeps its size); `keyboard`: the
  /// focus goes to the output in use.
  fn open_list(&mut self, keyboard: bool) {
    self.outputs = load_outputs();
    self.layout = self.layout.with_list(self.outputs.len(), 0);
    if keyboard {
      let current = self.current_output();
      let k = self.outputs.iter().position(|o| Some(o.id.as_str()) == current).unwrap_or(0);
      self.ui.focus = self.layout.list_open().then_some(Hit::Choice(k));
      self.layout = self.layout.scrolled_to(k);
    }
    self.ui.tip = None;
    self.ui.hover = None;
    self.invalidate();
  }

  fn close_list(&mut self) {
    self.outputs.clear();
    self.layout = self.layout.with_list(0, 0);
    if matches!(self.ui.focus, Some(Hit::Choice(_))) {
      self.ui.focus = Some(Hit::Name);
    }
    self.ui.hover = None;
    self.invalidate();
  }

  fn current_output(&self) -> Option<&str> {
    self.rows.first().and_then(|r| match &r.target {
      Target::Device(id) => Some(id.as_str()),
      Target::App(_) | Target::Channel(_) => None,
    })
  }

  /// The fix button. A fix that only shows a window runs inside the click, like the gear row:
  /// Windows lets a window come to the front then, not a loop pass later (an already open window
  /// stayed behind the others and nothing seemed to happen). The others go to the service loop as
  /// the menu's (`take_fix` -> `TrayAction::Fix`). One that asks for administrator leaves the
  /// flyout open and in front meanwhile: the UAC prompt of a process that gave up the foreground
  /// only flashes on the taskbar. The prompt, the script's window or the main window then take
  /// the foreground, which closes the flyout. `other`: the second choice's button, the same way.
  fn fix(&mut self, other: bool) -> Reply {
    let picked = self.notice.as_ref().and_then(|n| if other { n.other.as_ref().map(|o| &o.1) } else { Some(&n.fix) });
    let Some(fix) = picked.cloned().filter(|_| !self.fix_sent) else {
      return Reply::done();
    };
    info!("[Flyout] fix picked: {fix:?}");
    if fix.shows_window() {
      self.close();
      return Reply::show(fix);
    }
    let admin = fix.asks_admin();
    FIX.with(|q| {
      if let Ok(mut q) = q.try_borrow_mut() {
        *q = Some(fix);
      }
    });
    if admin {
      self.fix_sent = true;
      return Reply::done();
    }
    self.close();
    Reply::hide()
  }

  /// Output `k` of the list picked: the service switches to it, the list closes.
  fn pick(&mut self, k: usize) {
    if let Some(change) = pick_output(&self.outputs, self.current_output(), k) {
      info!("[Flyout] output picked: {change:?}");
      push_change(change);
      // The new output's name, volume and sessions once the service switched.
      self.read_back_soon();
    }
    self.close_list();
  }

  fn step(&mut self, i: usize, delta: f32) {
    if let Some(row) = self.rows.get(i) {
      // A step is the same percent on every row (the mic's slider reaches 300 %).
      let v = ((row.volume * row.max + delta) * 100.0).round() / 100.0 / row.max;
      self.set_volume(i, v.clamp(0.0, 1.0), true);
    }
  }

  /// Moving a slider unmutes, as the Windows sliders do. `save`: the end of a change.
  fn set_volume(&mut self, i: usize, volume: f32, save: bool) {
    let Some(row) = self.rows.get_mut(i) else { return };
    let unmute = row.muted;
    row.volume = volume;
    row.muted = false;
    if unmute {
      apply_mute(row);
    }
    apply_volume(row, save);
    if save {
      self.read_back_soon();
    }
    self.invalidate();
  }

  fn toggle_mute(&mut self, i: usize) {
    let Some(row) = self.rows.get_mut(i).filter(|r| r.mutes()) else { return };
    row.muted = !row.muted;
    apply_mute(row);
    self.read_back_soon();
    self.invalidate();
  }

  fn save(&mut self, i: usize) {
    if let Some(row) = self.rows.get(i)
      && !matches!(row.target, Target::Device(_))
    {
      apply_volume(row, true);
    }
    self.read_back_soon();
  }

  /// The next refresh in `READ_BACK`: the row then shows where Windows really put it (less than
  /// dragged when the app's channel is lower than that).
  fn read_back_soon(&mut self) {
    self.refreshed_at = Instant::now().checked_sub(REFRESH.saturating_sub(READ_BACK)).unwrap_or_else(Instant::now);
  }

  fn set_hover(&mut self, hit: Option<Hit>) {
    if self.ui.hover != hit {
      self.ui.hover = hit;
      self.ui.tip = None;
      self.hovered_at = Instant::now();
      self.invalidate();
    }
  }

  fn track_leave(&mut self) {
    if self.tracking_leave {
      return;
    }
    let mut tme = TRACKMOUSEEVENT {
      cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
      dwFlags: TME_LEAVE,
      hwndTrack: self.hwnd,
      dwHoverTime: 0,
    };
    // SAFETY: `tme` is a local naming the flyout's own window.
    self.tracking_leave = unsafe { TrackMouseEvent(&mut tme) }.is_ok();
  }

  fn invalidate(&self) {
    // SAFETY: the flyout's own handle; only queues a paint.
    unsafe {
      let _ = InvalidateRect(Some(self.hwnd), None, false);
    }
  }

  fn paint(&mut self) {
    let mut ps = PAINTSTRUCT::default();
    let apps = self.rows.iter().any(|r| matches!(r.target, Target::App(_)));
    let note = (!apps).then(|| tr("No app is playing sound"));
    // SAFETY: Begin/EndPaint pair on the flyout's own window inside its WM_PAINT; the DC is used
    // only between them.
    unsafe {
      let hdc = BeginPaint(self.hwnd, &mut ps);
      let texts = Texts { note, issue: self.notice.as_ref() };
      let painted = paint::paint(hdc, &self.layout, &self.rows, &self.outputs, self.ui, &self.palette, &texts);
      let _ = EndPaint(self.hwnd, &ps);
      // Once, not on every frame.
      if let Err(e) = painted
        && !std::mem::replace(&mut self.paint_failed, true)
      {
        warn!("[Flyout] drawing failed: {e}");
      }
    }
  }
}

/// The stop after `focus` (before it: `back`), around the ends; from none the first (last) one.
fn next_stop(stops: &[Hit], focus: Option<Hit>, back: bool) -> Option<Hit> {
  let n = stops.len();
  let at = focus.and_then(|f| stops.iter().position(|s| *s == f));
  let next = match (at, back) {
    (None, false) => 0,
    (None, true) => n.checked_sub(1)?,
    (Some(i), false) => (i + 1) % n,
    (Some(i), true) => (i + n - 1) % n,
  };
  stops.get(next).copied()
}

fn apply_volume(row: &Row, save: bool) {
  match &row.target {
    Target::Device(id) => set_endpoint_volume(id, row.volume),
    Target::App(exe) => push_change(Change::Volume { exe: exe.clone(), volume: row.volume, save }),
    Target::Channel(channel) => push_change(channel_change(*channel, row, save)),
  }
}

fn apply_mute(row: &Row) {
  match &row.target {
    Target::Device(id) => set_endpoint_mute(id, row.muted),
    Target::App(exe) => push_change(Change::Mute { exe: exe.clone(), muted: row.muted }),
    Target::Channel(channel) => push_change(channel_change(*channel, row, true)),
  }
}

fn channel_change(channel: MixChannel, row: &Row, save: bool) -> Change {
  // Whole percent, as the window's slider steps.
  let volume = (row.volume * row.max * 100.0).round() / 100.0;
  Change::Channel { channel, volume, muted: row.muted, save }
}

fn push_change(change: Change) {
  CHANGES.with(|q| {
    if let Ok(mut q) = q.try_borrow_mut() {
      queue_change(&mut q, change);
    }
  });
}

/// A drag sends a volume per mouse move: of a run for one app or channel only the last counts
/// (saved when any of them was).
fn queue_change(queue: &mut Vec<Change>, change: Change) {
  match (queue.last_mut(), change) {
    (Some(Change::Volume { exe: last, volume: v, save: s }), Change::Volume { exe, volume, save }) if *last == exe => {
      (*v, *s) = (volume, *s | save);
    }
    (
      Some(Change::Channel { channel: last, volume: v, muted: m, save: s }),
      Change::Channel { channel, volume, muted, save },
    ) if *last == channel => (*v, *m, *s) = (volume, muted, *s | save),
    (_, change) => queue.push(change),
  }
}

impl AppIcon {
  /// The icon of `pid`'s exe at `size` pixels: its own icon resource, else the shell's image (a
  /// packaged app's logo, or the shell's icon for the file), else Windows' stock application icon.
  fn load(pid: u32, size: i32) -> Result<Self, String> {
    // A Win32 path: shell calls fail (E_FAIL) on the `\Device\...` form `get_exe_path_from_pid` gives.
    let path = crate::takeover::image_path(pid).map(|p| p.to_string_lossy().into_owned());
    let mut why = match &path {
      Some(p) => match Self::from_exe(p, size) {
        Ok(icon) => return Ok(icon),
        Err(e) => format!("{p}: {e}"),
      },
      None => "no exe path".to_owned(),
    };
    // Packaged apps (an AUMID) have no icon in their exe; their logo is the Start menu entry's.
    let shell_name = app_user_model_id(pid).map(|id| format!(r"shell:AppsFolder\{id}")).or(path);
    if let Some(name) = shell_name {
      match Self::from_shell(&name, size) {
        Ok(icon) => {
          debug!("[Flyout] {why}; the shell's image of {name}");
          return Ok(icon);
        }
        Err(e) => why = format!("{why}; shell image of {name}: {e}"),
      }
    }
    let icon = Self::stock(size).map_err(|e| format!("{why}; stock icon: {e}"))?;
    debug!("[Flyout] {why}; the stock application icon");
    Ok(icon)
  }

  fn from_exe(path: &str, size: i32) -> Result<Self, String> {
    Self::from_resource(path, 0, size)
  }

  fn from_resource(path: &str, index: i32, size: i32) -> Result<Self, String> {
    let mut icon = HICON::default();
    // SAFETY: a local path string and a local out handle; the icon is owned by the returned value.
    let hr =
      unsafe { SHDefExtractIconW(&HSTRING::from(path), index, 0, Some(&mut icon), None, size.clamp(16, 256) as u32) };
    if hr == S_FALSE {
      return Err("no icon resource".to_owned());
    }
    if hr.is_err() || icon.is_invalid() {
      return Err(format!("SHDefExtractIconW: {hr:?}"));
    }
    Ok(Self(icon))
  }

  /// What Explorer shows for the parsing name `name`, as an icon of `size` pixels.
  fn from_shell(name: &str, size: i32) -> Result<Self, String> {
    let size = size.clamp(16, 256);
    // Mask rows are WORD-aligned; all zero, so the color bitmap's alpha decides.
    let mask_bits = vec![0u8; ((size as usize).div_ceil(16) * 2) * size as usize];
    // SAFETY: COM is initialized on this thread (the service's main thread, or the test); the bitmaps
    // made here are deleted here once `CreateIconIndirect` copied them; the icon is owned by the result.
    unsafe {
      let factory: IShellItemImageFactory =
        SHCreateItemFromParsingName(&HSTRING::from(name), None).map_err(|e| format!("{e}"))?;
      // shortcut: the bitmap's alpha is premultiplied and taken as straight, so soft edges come out a
      // little dark; convert it if that shows.
      let color = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY).map_err(|e| format!("{e}"))?;
      let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
      let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
      let icon = CreateIconIndirect(&info);
      let _ = DeleteObject(color.into());
      let _ = DeleteObject(mask.into());
      icon.map(Self).map_err(|e| format!("{e}"))
    }
  }

  /// Windows' generic application icon.
  fn stock(size: i32) -> Result<Self, String> {
    let mut info = SHSTOCKICONINFO { cbSize: size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
    // SAFETY: a local struct with its size set; only its location fields are filled (no handle).
    unsafe { SHGetStockIconInfo(SIID_APPLICATION, SHGSI_ICONLOCATION, &mut info) }.map_err(|e| format!("{e}"))?;
    let len = info.szPath.iter().position(|&c| c == 0).unwrap_or(info.szPath.len());
    let path = String::from_utf16_lossy(info.szPath.get(..len).unwrap_or_default());
    Self::from_resource(&path, info.iIcon, size)
  }
}

/// A packaged app's Application User Model ID; `None` for a plain exe.
fn app_user_model_id(pid: u32) -> Option<String> {
  let mut buf = [0u16; 256]; // APPLICATION_USER_MODEL_ID_MAX_LENGTH is 130
  let mut len = buf.len() as u32;
  // SAFETY: the handle is closed before returning; the buffer is local and `len` is its length.
  unsafe {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let err = GetApplicationUserModelId(handle, &mut len, Some(PWSTR(buf.as_mut_ptr())));
    let _ = CloseHandle(handle);
    // `len` counts the terminating zero.
    let id = buf.get(..(len as usize).saturating_sub(1)).filter(|id| err == ERROR_SUCCESS && !id.is_empty())?;
    Some(String::from_utf16_lossy(id))
  }
}

impl Drop for AppIcon {
  fn drop(&mut self) {
    // SAFETY: an icon this value owns, destroyed once.
    let _ = unsafe { DestroyIcon(self.0) };
  }
}

impl PerMonitorDpi {
  /// The service declares no DPI awareness: the flyout's window, its position and the icon's
  /// rectangle all use per-monitor physical pixels, sharp at any display scaling.
  fn enter() -> Self {
    // SAFETY: a system constant; returns the context to put back (null on failure, and setting
    // null back fails harmlessly).
    Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
  }
}

impl Drop for PerMonitorDpi {
  fn drop(&mut self) {
    // SAFETY: the context `enter` got back from Windows.
    unsafe {
      SetThreadDpiAwarenessContext(self.0);
    }
  }
}

#[cfg(test)]
mod tests;

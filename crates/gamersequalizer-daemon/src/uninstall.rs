//! "Uninstall from Windows" (Settings): removes everything the app registered in the system.
//!
//! - Microphone / output effects (APO) and the installed app: elevated
//!   `scripts/apo-uninstall.ps1` puts back each device's effect settings from the installer's
//!   backups, takes our classes off every audio device (and cleans up any empty slot modes we
//!   added), unregisters them and deletes the DLL, the backups once restored, any legacy
//!   backups, the app's exe in Program Files (once it exited) and any temporary scripts staged
//!   in `%LOCALAPPDATA%\GamersEqualizer\scripts`.
//! - Start with Windows (`HKCU\...\Run`) and the notification registration (`notify.rs`).
//! - Optionally the user's settings and profiles (`%APPDATA%\GamersEqualizer`). This process and
//!   the background service keep files open there (the log), so a hidden helper deletes them once
//!   every app process has exited.
//!
//! A copy in the folder the ZIP was unpacked to is the user's to delete.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use log::{info, warn};

use crate::win_audio::apo_install::{self, ps_quote};

const DATA_DIRS: [&str; 1] = ["GamersEqualizer"];
/// No console window for the helper.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How long the helper waits for the app processes to exit before deleting anyway.
const WAIT_FOR_EXIT_SECS: u32 = 20;

/// Does everything that can fail before the app exits. On `Err` nothing irreversible has
/// happened yet when the APO step failed (e.g. the UAC prompt was cancelled); the caller shows it
/// and keeps running. On `Ok` the caller stops the background service and exits.
pub fn uninstall_all(remove_user_data: bool) -> Result<(), String> {
  // First, so a cancelled UAC prompt leaves the rest untouched.
  if apo_install::is_registered() {
    apo_install::launch_uninstall(apo_install::ScriptRun::FromApp)?;
    info!("[Uninstall] APO uninstaller started");
  } else {
    // No elevated uninstaller ran; remove any previously staged scripts directly.
    apo_install::cleanup_staged_scripts();
  }
  if let Err(e) = crate::autostart::set_autostart(false) {
    // Not fatal: the other parts still go; the user sees the entry in Task Manager > Startup.
    warn!("[Uninstall] could not remove autostart: {e}");
  }
  if let Err(e) = crate::notify::unregister() {
    warn!("[Uninstall] {e}");
  }
  if remove_user_data {
    spawn_data_cleanup()?;
  }
  Ok(())
}

fn spawn_data_cleanup() -> Result<(), String> {
  // Not `storage::app_data_dir`: its "." fallback would delete a folder in the current directory.
  let app_data = std::env::var_os("APPDATA").map(PathBuf::from).ok_or("APPDATA is not set")?;
  let dirs: Vec<PathBuf> = DATA_DIRS.iter().map(|d| app_data.join(d)).filter(|p| p.exists()).collect();
  if dirs.is_empty() {
    return Ok(());
  }
  let exe_stem = std::env::current_exe()
    .ok()
    .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
    .ok_or("could not determine the app's process name")?;
  let script = cleanup_script(&exe_stem, &dirs);
  Command::new(apo_install::powershell_exe()?)
    .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
    .creation_flags(CREATE_NO_WINDOW)
    .spawn()
    .map_err(|e| format!("could not start the data cleanup: {e}"))?;
  info!("[Uninstall] user data cleanup scheduled for {dirs:?}");
  Ok(())
}

/// Waits for all `exe_stem` processes (this window and the background service), then deletes
/// the folders, retrying a few times while a file is still held open.
fn cleanup_script(exe_stem: &str, dirs: &[PathBuf]) -> String {
  let quoted: Vec<String> = dirs.iter().map(|d| ps_quote(&d.to_string_lossy())).collect();
  format!(
    "Wait-Process -Name {} -Timeout {WAIT_FOR_EXIT_SECS} -ErrorAction SilentlyContinue; \
     foreach ($p in @({})) {{ for ($i = 0; $i -lt 10 -and (Test-Path -LiteralPath $p); $i++) {{ \
     Remove-Item -LiteralPath $p -Recurse -Force -ErrorAction SilentlyContinue; Start-Sleep -Seconds 1 }} }}",
    ps_quote(exe_stem),
    quoted.join(", ")
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn paths_are_single_quoted_literals() {
    let script = cleanup_script("game's eq", &[PathBuf::from(r"C:\Users\O'Neil\AppData\Roaming\GamersEqualizer")]);
    assert!(script.contains("-Name 'game''s eq'"));
    assert!(script.contains(r"@('C:\Users\O''Neil\AppData\Roaming\GamersEqualizer')"));
    assert!(!script.contains('"'));
  }
}

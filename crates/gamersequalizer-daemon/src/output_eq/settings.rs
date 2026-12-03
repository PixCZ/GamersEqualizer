//! Output EQ settings, persisted as `%APPDATA%\GamersEqualizer\profiles\output_eq.json`.
//! Missing or corrupt file -> defaults (logged); the app keeps running.

use crate::storage::{load_json, save_json};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const SETTINGS_FILE: &str = "output_eq.json";
pub const GAME_INTENSITY_MIN: f32 = 0.0;
pub const GAME_INTENSITY_MAX: f32 = 1.5;
pub const GAME_INTENSITY_DEFAULT: f32 = 1.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputEqSettings {
  /// Master switch: off = output EQ and the whole mic chain pass audio through.
  pub enabled: bool,
  /// Headphone correction layer on/off (A/B test).
  pub headphone_enabled: bool,
  /// Output endpoint id -> headphone profile name (`profiles/headphones/<name>.json`).
  pub headphone_by_device: BTreeMap<String, String>,
  /// Game profile layer on/off.
  pub game_enabled: bool,
  /// Switch the game profile by the game in the foreground.
  pub auto_detect: bool,
  /// Use launcher metadata (Steam, Epic, GOG, Ubisoft, Microsoft Store) to identify games.
  pub detect_launchers: bool,
  /// Match exe / product / launcher names against profile names.
  pub detect_names: bool,
  /// No profile of its own: use the built-in profile of the game's genre (`genre`).
  pub detect_genres: bool,
  /// Game profile used while no game is detected (None = no game EQ).
  pub fallback_game_profile: Option<String>,
  /// exe name (lowercase) -> game profile name. Empty name = "not a game, never switch".
  pub bindings: BTreeMap<String, String>,
  /// Preamp from the average level (profiles sound equally loud) instead of the highest
  /// boost (never clips, but strong profiles sound quieter).
  pub loudness_match: bool,
  /// Chat channel (Discord & co.): its profile replaces the game profile on those apps'
  /// streams. Off = flat (headphone correction only). Needs the stream EQ APO.
  pub chat_enabled: bool,
  pub chat_profile: Option<String>,
  /// Media channel (browsers, music players), same as chat.
  pub media_enabled: bool,
  pub media_profile: Option<String>,
  /// Version of the built-in genre profiles already written to `profiles/game` (0 = none).
  pub builtin_game_presets: u32,
  /// The SteelSeries Sonar profiles were imported (offered on the first-start setup card, or the
  /// button on the Game tab). The offer is not shown again once they are in.
  pub imported_sonar: bool,
  /// Per-game-profile EQ strength multiplier (`0.0..=1.5`; `1.0` is omitted to keep JSON clean).
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub game_intensity_by_profile: BTreeMap<String, f32>,
  /// Fields from a newer version of the app, kept so a save here does not drop them.
  #[serde(flatten)]
  pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for OutputEqSettings {
  fn default() -> Self {
    Self {
      enabled: true,
      headphone_enabled: true,
      headphone_by_device: BTreeMap::new(),
      game_enabled: true,
      auto_detect: true,
      detect_launchers: true,
      detect_names: true,
      detect_genres: true,
      fallback_game_profile: None,
      bindings: BTreeMap::new(),
      loudness_match: true,
      chat_enabled: true,
      chat_profile: None,
      media_enabled: true,
      media_profile: None,
      builtin_game_presets: 0,
      imported_sonar: false,
      game_intensity_by_profile: BTreeMap::new(),
      extra: serde_json::Map::new(),
    }
  }
}

impl OutputEqSettings {
  /// Strength multiplier for `profile_name` (`0.0..=1.5`, default `1.0`).
  pub fn game_intensity(&self, profile_name: &str) -> f32 {
    self
      .game_intensity_by_profile
      .get(profile_name)
      .copied()
      .filter(|v| v.is_finite())
      .map_or(GAME_INTENSITY_DEFAULT, |v| v.clamp(GAME_INTENSITY_MIN, GAME_INTENSITY_MAX))
  }

  /// Stores the strength multiplier for `profile_name` rounded to hundredths; `1.0` removes it.
  pub fn set_game_intensity(&mut self, profile_name: &str, value: f32) {
    if !value.is_finite() {
      return;
    }
    let v = value.clamp(GAME_INTENSITY_MIN, GAME_INTENSITY_MAX);
    if (v - GAME_INTENSITY_DEFAULT).abs() < 0.005 {
      self.game_intensity_by_profile.remove(profile_name);
    } else {
      let rounded = (v * 100.0).round() / 100.0;
      self.game_intensity_by_profile.insert(profile_name.to_string(), rounded);
    }
  }
  pub fn load_or_default(path: &Path) -> Self {
    load_json(path, "OutputEq")
  }

  pub fn save(&self, path: &Path) -> std::io::Result<()> {
    save_json(path, self)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_field_from_a_newer_version_survives_load_and_save() {
    let dir = std::env::temp_dir().join(format!("ge_settings_newer_{}", std::process::id()));
    let path = dir.join(SETTINGS_FILE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, r#"{"enabled": false, "surround_mode": "7.1"}"#).unwrap();
    let loaded = OutputEqSettings::load_or_default(&path);
    assert!(!loaded.enabled);
    loaded.save(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(r#""surround_mode": "7.1""#), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn missing_or_corrupt_file_gives_defaults_and_roundtrip_works() {
    let dir = std::env::temp_dir().join(format!("ge_settings_test_{}", std::process::id()));
    let path = dir.join(SETTINGS_FILE);
    assert_eq!(OutputEqSettings::load_or_default(&path), OutputEqSettings::default());

    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, "{ not json").unwrap();
    assert_eq!(OutputEqSettings::load_or_default(&path), OutputEqSettings::default());

    let mut s = OutputEqSettings { enabled: false, ..Default::default() };
    s.bindings.insert("division2.exe".into(), "The Division 2".into());
    s.save(&path).unwrap();
    assert_eq!(OutputEqSettings::load_or_default(&path), s);

    // Old file without newer fields still loads.
    std::fs::write(&path, r#"{"enabled": false}"#).unwrap();
    let loaded = OutputEqSettings::load_or_default(&path);
    assert!(!loaded.enabled && loaded.auto_detect);
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn game_intensity_defaults_clamps_rounds_and_omits_one() {
    let mut s = OutputEqSettings::default();
    assert_eq!(s.game_intensity("CS2"), 1.0);
    s.set_game_intensity("CS2", 0.654);
    assert_eq!(s.game_intensity("CS2"), 0.65);
    assert_eq!(s.game_intensity_by_profile.get("CS2"), Some(&0.65));
    s.set_game_intensity("CS2", 2.5);
    assert_eq!(s.game_intensity("CS2"), 1.5);
    s.set_game_intensity("CS2", -0.5);
    assert_eq!(s.game_intensity("CS2"), 0.0);
    s.set_game_intensity("CS2", 1.002);
    assert_eq!(s.game_intensity("CS2"), 1.0);
    assert!(!s.game_intensity_by_profile.contains_key("CS2"), "1.0 is omitted from the map");
  }
}

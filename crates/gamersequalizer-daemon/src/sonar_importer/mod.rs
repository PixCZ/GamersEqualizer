pub mod converter;
pub mod migrations;
pub mod reader;
pub mod winsqlite;

use crate::storage::ProfileStorage;
pub use converter::convert_sonar_config;
pub use reader::{DEFAULT_SONAR_DB_PATH, SonarDbReader};

use gamersequalizer_common::profile::ParametricProfile;
use log::warn;
use std::path::Path;

pub struct ImportStats {
  pub total_imported: usize,
  pub game_presets: usize,
  pub custom_presets: usize,
}

/// True when Sonar's database or GG's preset scripts exist on disk (no SQLite or file parsing).
pub fn has_sonar_sources() -> bool {
  Path::new(DEFAULT_SONAR_DB_PATH).exists() || migrations::default_dir().exists()
}

/// Sonar's database and GG's preset scripts at their default places.
pub fn read_sonar_sources() -> Result<Vec<ParametricProfile>, String> {
  SonarDbReader::read_all_sources(Path::new(DEFAULT_SONAR_DB_PATH), &migrations::default_dir())
}

/// Copies every Sonar profile in; only this call (the user's "Import" click) adds Sonar profiles. A file of the same name with other content
/// (the user's edits) is moved to the deleted folder first; when that fails it stays.
pub fn import_sonar(profiles: &[ParametricProfile], storage: &ProfileStorage) -> ImportStats {
  let mut stats = ImportStats { total_imported: 0, game_presets: 0, custom_presets: 0 };
  for profile in profiles {
    let file = format!("{}.json", ProfileStorage::sanitize_filename(&profile.name));
    let path = storage.get_vad_directory(profile.vad_type).join(file);
    if let Ok(old) = std::fs::read_to_string(&path) {
      // The same text `save_profile` writes: an untouched import is not moved.
      if serde_json::to_string_pretty(profile).ok().as_deref() != Some(old.as_str())
        && let Err(e) = storage.move_to_deleted(&path)
      {
        warn!("[Sonar] kept {} (not replaced): {e}", path.display());
        continue;
      }
    }
    match storage.save_profile(profile) {
      Ok(_) => {
        stats.total_imported += 1;
        if profile.vad_type == gamersequalizer_common::profile::VadType::Game {
          stats.game_presets += 1;
        }
        if profile.is_custom {
          stats.custom_presets += 1;
        }
      }
      Err(e) => warn!("[Sonar] could not save {}: {e}", profile.name),
    }
  }
  stats
}

/// "game/<file name>" in lowercase: one file per channel and name (NTFS ignores case).
fn profile_key(p: &ParametricProfile) -> String {
  format!("{}/{}", p.vad_type.as_str(), ProfileStorage::sanitize_filename(&p.name).to_lowercase())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::storage::DELETED_DIR;
  use gamersequalizer_common::profile::VadType;

  #[test]
  fn import_moves_a_changed_profile_to_the_deleted_folder_first() {
    let dir = std::env::temp_dir().join(format!("ge_sonar_import_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = ProfileStorage::new(&dir);
    let a = ParametricProfile::new("Apex", VadType::Game);
    import_sonar(std::slice::from_ref(&a), &storage);
    let file = storage.get_vad_directory(VadType::Game).join("Apex.json");
    let sonar = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, "{\"edited\": true}").unwrap();

    import_sonar(std::slice::from_ref(&a), &storage);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), sonar, "Sonar's version is in place");
    let deleted = dir.join(DELETED_DIR).join("Apex.json");
    assert_eq!(std::fs::read_to_string(&deleted).unwrap(), "{\"edited\": true}", "the user's copy is kept");

    import_sonar(std::slice::from_ref(&a), &storage);
    assert_eq!(std::fs::read_dir(dir.join(DELETED_DIR)).unwrap().count(), 1, "an unchanged profile is not moved");
    let _ = std::fs::remove_dir_all(&dir);
  }
}

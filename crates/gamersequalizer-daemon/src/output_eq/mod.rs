//! Output EQ = headphone correction (per output device, e.g. from AutoEQ) followed by the game
//! profile (switched by game detection), sent as one band list to the output APO through
//! shared memory. The master switch also bypasses the microphone chain.
//!
//! Chat / media channels: the output APO runs after the mix, so Discord and the browser get
//! headphone + game there too. The stream APO (one instance per app stream, before the mix)
//! runs `channel profile + inverted game profile` on streams the daemon paired with a chat or
//! media app, so those end up with headphone + channel profile. Their preamp is the
//! difference between their own auto-preamp and the output's.
//!
//! Two processes run this engine (daemon and GUI). They stay consistent because:
//! - settings and profiles live in files; the writer bumps `out_settings_version` and the
//!   other process reloads;
//! - only the *detection owner* (the daemon, or the GUI when no daemon runs) decides the
//!   active game and publishes it in shared memory; everyone follows that value.
//!
//! Both then compute the same bands from the same inputs, so either may publish them.

pub mod auto_preamp;
pub mod autoeq;
pub mod game_match;
pub mod game_presets;
pub mod genre;
pub mod launchers;
pub mod settings;
pub mod share_text;

use crate::storage::ProfileStorage;
use crate::win_audio::game_detector::{GameForegroundEvent, is_process_running};
use auto_preamp::{CombinedEngineResult, compute_combined_engine};
use game_match::{GameFacts, GameMatch};
use gamersequalizer_common::biquad::{MAX_OUT_EQ_BANDS, MAX_STREAM_EQ_BANDS};
use gamersequalizer_common::profile::{BiquadBand, ParametricProfile, VadType, expand_slopes, invert_bands};
use gamersequalizer_common::shm::{ActiveGame, ShmHeader};
use gamersequalizer_common::streams::StreamBus;
use log::{info, warn};
use settings::OutputEqSettings;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

mod detection;
mod profiles;
mod publish;

pub use detection::*;
pub use profiles::*;
pub use publish::scale_bands;

const RECENT_APPS: usize = 12;

/// Loudness matching lets EQ peaks go at most this far above 0 dBFS (the APO's soft limiter
/// handles them); a stronger boost is still partly compensated.
const MATCH_MAX_PEAK_DB: f32 = 3.0;

/// Which layer of the output EQ a profile / edit belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLayer {
  Headphone,
  Game,
  Chat,
  Media,
}

impl OutputLayer {
  /// The stream channel of a chat / media layer.
  pub fn bus(self) -> Option<StreamBus> {
    match self {
      OutputLayer::Chat => Some(StreamBus::Chat),
      OutputLayer::Media => Some(StreamBus::Media),
      OutputLayer::Headphone | OutputLayer::Game => None,
    }
  }

  /// Profile storage category for game / chat / media (None = headphones folder).
  pub fn vad(self) -> Option<VadType> {
    match self {
      OutputLayer::Headphone => None,
      OutputLayer::Game => Some(VadType::Game),
      OutputLayer::Chat => Some(VadType::Chat),
      OutputLayer::Media => Some(VadType::Media),
    }
  }
}

type BusResult = (CombinedEngineResult, f32, f32);

pub struct OutputEq {
  storage: ProfileStorage,
  settings_path: PathBuf,
  pub settings: OutputEqSettings,
  pub headphone_profiles: Vec<ParametricProfile>,
  pub game_profiles: Vec<ParametricProfile>,
  pub chat_profiles: Vec<ParametricProfile>,
  pub media_profiles: Vec<ParametricProfile>,
  /// Output endpoint the headphone profile is chosen for (the Master output).
  pub output_device: Option<String>,
  pub active_game: Option<ActiveGame>,
  pub recent_apps: VecDeque<RecentApp>,
  /// Curves for the UI (headphone, game, combined) and the auto-preamp.
  pub result: CombinedEngineResult,
  /// Volume change actually applied (automatic preamp + profile gains), dB.
  pub preamp_db: f32,
  /// Highest level of the combined curve after the preamp; > 0 = the limiter works.
  pub peak_after_db: f32,
  /// Cached `(result, preamp_db, peak_after_db)` for Chat / Media, cleared on `recompute` / `reload`.
  chat_result: Option<BusResult>,
  media_result: Option<BusResult>,
  /// (pid, full path) of the active game; only the detection owner tracks it.
  tracked: Option<(u32, String)>,
  /// This process decides the active game (set by `tick` / `on_foreground`).
  is_owner: bool,
  last_alive_check: Instant,
  /// Per exe path. `true`: with the genre this process looked up as the owner, final. `false`:
  /// launcher facts alone, the genre is asked again.
  facts_cache: HashMap<String, (GameFacts, bool)>,
  genres: genre::GenreLookup,
  seen_settings_version: Option<u32>,
}

impl OutputEq {
  pub fn new(storage: ProfileStorage) -> Self {
    let settings_path = storage.base_dir().join(settings::SETTINGS_FILE);
    let settings = OutputEqSettings::load_or_default(&settings_path);
    let genres = genre::GenreLookup::new(storage.base_dir());
    let mut engine = Self {
      headphone_profiles: storage.load_layer_profiles(OutputLayer::Headphone),
      game_profiles: storage.load_layer_profiles(OutputLayer::Game),
      chat_profiles: storage.load_layer_profiles(OutputLayer::Chat),
      media_profiles: storage.load_layer_profiles(OutputLayer::Media),
      storage,
      settings_path,
      settings,
      output_device: None,
      active_game: None,
      recent_apps: VecDeque::with_capacity(RECENT_APPS),
      result: compute_combined_engine(&[], &[], 48_000.0),
      preamp_db: 0.0,
      peak_after_db: 0.0,
      chat_result: None,
      media_result: None,
      tracked: None,
      is_owner: false,
      last_alive_check: Instant::now(),
      facts_cache: HashMap::new(),
      genres,
      seen_settings_version: None,
    };
    engine.recompute();
    engine
  }

  /// Persist settings and tell the other process.
  pub fn save_settings(&mut self, shm: Option<&ShmHeader>) {
    if let Err(e) = self.settings.save(&self.settings_path) {
      warn!("[OutputEq] could not save {}: {e}", self.settings_path.display());
    }
    self.notify(shm);
    self.re_resolve(shm);
    self.apply(shm);
  }

  /// Re-read the profile folders (after a Sonar import).
  pub fn reload(&mut self) {
    self.settings = OutputEqSettings::load_or_default(&self.settings_path);
    for layer in [OutputLayer::Headphone, OutputLayer::Game, OutputLayer::Chat, OutputLayer::Media] {
      *self.layer_profiles_mut(layer) = self.storage.load_layer_profiles(layer);
    }
    self.facts_cache.clear();
    self.chat_result = None;
    self.media_result = None;
  }
}

#[cfg(test)]
mod tests;

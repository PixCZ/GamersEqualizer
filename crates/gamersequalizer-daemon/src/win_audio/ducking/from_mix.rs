//! Whether Automatic ChatMix lowers a game from the output mix (`mix`) instead of at its stream.
//! With spatial sound on, every playing game: a game can send sound past the per-app (stream)
//! effects (DEVLOG Milestone 19), also while its stream still plays something, and lowering at the
//! stream is then not heard (DEVLOG Milestone 79). The service logs it (`Ducking::tick`) and the
//! window shows it (`AppState::ducking_from_mix`), both with this rule.

use gamersequalizer_common::streams::{StreamBus, StreamTable};
use std::sync::atomic::Ordering;

use super::view;

/// `enabled`: Automatic ChatMix is on. `spatial_on`: spatial sound on the default output. `streams`:
/// the APO's stream table and the time now, None while nothing is known. A game plays while a stream
/// on the Game bus is fresh: free slots, those of an earlier audiodg and a paused game are not.
pub fn lowers_from_mix(enabled: bool, spatial_on: bool, streams: Option<(&StreamTable, u64)>) -> bool {
  let r = Ordering::Relaxed;
  enabled
    && spatial_on
    && streams.is_some_and(|(table, now_hns)| {
      table.slots.iter().any(|s| {
        s.owner.load(Ordering::Acquire) != 0
          && StreamBus::from_u32(s.bus.load(r)) == StreamBus::Game
          && view::is_fresh(s.last_audio_hns.load(r), now_hns)
      })
    })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_a_playing_game_under_spatial_sound() {
    let mut mem: Box<std::mem::MaybeUninit<StreamTable>> = Box::new_uninit();
    // SAFETY: all-zero bytes are a valid StreamTable (atomics only), like a fresh mapping.
    let table = unsafe {
      std::ptr::write_bytes(mem.as_mut_ptr(), 0, 1);
      mem.assume_init()
    };
    let now = 1_000_000_000;
    let look = |enabled, spatial_on| lowers_from_mix(enabled, spatial_on, Some((&table, now)));
    assert!(!look(true, true), "no stream");
    table.slots[0].owner.store(1, Ordering::Relaxed);
    table.slots[0].bus.store(StreamBus::Game.to_u32(), Ordering::Relaxed);
    table.slots[0].last_audio_hns.store(now, Ordering::Relaxed);
    assert!(look(true, true));
    assert!(!look(true, false));
    assert!(!look(false, true));
  }
}

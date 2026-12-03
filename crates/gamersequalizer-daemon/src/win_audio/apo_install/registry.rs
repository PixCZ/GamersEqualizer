//! The endpoints' effect lists under HKLM.

use super::*;

pub(super) fn endpoints_root(flow: Flow) -> String {
  format!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\{}", flow.as_str())
}

pub(super) fn endpoint_has_any_clsid(flow: Flow, guid: &str) -> bool {
  let lists = endpoint_fx_lists(flow, guid);
  lists.iter().any(|list| flow.clsids().iter().any(|clsid| list.contains(clsid)))
}

/// True only when all required CLSIDs sit in composite slots whose streaming modes include the
/// Default processing mode and whose own legacy value (SFX `,1`/`,5`, MFX `,6`, EFX `,7`) does not
/// shadow them. A legacy value on another slot is harmless (measured: `,5`/`,6` left `,15` running).
pub(super) fn endpoint_has_apo(flow: Flow, guid: &str) -> bool {
  let key = format!("{}\\{guid}\\FxProperties", endpoints_root(flow));
  let slots = FX_LIST_VALUES.map(|n| string_value(HKEY_LOCAL_MACHINE, &key, n));
  let modes = FX_MODE_VALUES.map(|(_, n)| string_value(HKEY_LOCAL_MACHINE, &key, n));
  let legacy = FX_LEGACY_VALUES.map(|(_, n)| string_value(HKEY_LOCAL_MACHINE, &key, n));
  endpoint_fx_configured(flow, &slots, &modes, &legacy)
}

pub(super) fn endpoint_fx_configured(
  flow: Flow,
  slots: &[Option<String>; 3],
  modes: &[Option<String>; 3],
  legacy: &[Option<String>; 4],
) -> bool {
  let in_use = |raw: &Option<String>| {
    raw
      .as_deref()
      .is_some_and(|raw| raw.split('\n').map(str::trim).any(|s| !s.is_empty() && !s.eq_ignore_ascii_case(NULL_GUID)))
  };
  // FX_LEGACY_VALUES order: LFX, SFX, MFX, EFX; slots: SFX, MFX, EFX.
  let [lfx, sfx, mfx, efx] = legacy;
  let shadowed = [in_use(lfx) || in_use(sfx), in_use(mfx), in_use(efx)];
  flow.clsids().iter().all(|clsid| {
    slots.iter().zip(modes.iter()).zip(shadowed).any(|((slot, mode), shadowed)| {
      let has_clsid = slot.as_deref().is_some_and(|s| s.to_ascii_lowercase().contains(clsid));
      let has_mode = mode.as_deref().is_some_and(|m| m.to_ascii_lowercase().contains(DEFAULT_PROCESSING_MODE));
      has_clsid && has_mode && !shadowed
    })
  })
}

/// The endpoint's composite effect lists, lowercased. Only these: the install script writes
/// nothing else (a legacy value is copied into the composite list, never edited).
pub(super) fn endpoint_fx_lists(flow: Flow, guid: &str) -> Vec<String> {
  let key = format!("{}\\{guid}\\FxProperties", endpoints_root(flow));
  FX_LIST_VALUES
    .iter()
    .filter_map(|value| string_value(HKEY_LOCAL_MACHINE, &key, value))
    .map(|l| l.to_ascii_lowercase())
    .collect()
}

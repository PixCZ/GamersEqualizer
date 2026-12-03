//! Reading registry keys and values (endpoint and COM registration, launchers, spatial sound, theme).

use crate::wide::wide;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
  HKEY, KEY_READ, REG_ROUTINE_FLAGS, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ,
  RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::core::{PCWSTR, PWSTR};

/// Bound for the enumeration (a PC never has this many endpoints or launcher entries).
const MAX_SUBKEYS: u32 = 4096;

/// Names of the subkeys of `key`; empty when it does not open.
pub fn subkeys(root: HKEY, key: &str) -> Vec<String> {
  let key_w = wide(key);
  let mut hkey = HKEY::default();
  let mut out = Vec::new();
  // SAFETY: the handle is closed below; the name buffer is a local array of the size passed.
  unsafe {
    if RegOpenKeyExW(root, PCWSTR(key_w.as_ptr()), Some(0), KEY_READ, &mut hkey) != ERROR_SUCCESS {
      return out;
    }
    for index in 0..MAX_SUBKEYS {
      let mut name = [0u16; 256];
      let mut len = name.len() as u32;
      if RegEnumKeyExW(hkey, index, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) != ERROR_SUCCESS {
        break;
      }
      out.push(String::from_utf16_lossy(name.get(..len as usize).unwrap_or_default()));
    }
    let _ = RegCloseKey(hkey);
  }
  out
}

pub fn key_exists(root: HKEY, key: &str) -> bool {
  let key_w = wide(key);
  let mut hkey = HKEY::default();
  // SAFETY: NUL-terminated key name owned by this frame; the handle is closed right away.
  unsafe {
    if RegOpenKeyExW(root, PCWSTR(key_w.as_ptr()), Some(0), KEY_READ, &mut hkey) != ERROR_SUCCESS {
      return false;
    }
    let _ = RegCloseKey(hkey);
  }
  true
}

/// REG_SZ or REG_MULTI_SZ as one string: the terminating NULs dropped, the ones between the
/// strings of a REG_MULTI_SZ become '\n'.
pub fn string_value(root: HKEY, key: &str, value: &str) -> Option<String> {
  let bytes = raw_value(root, key, value, RRF_RT_REG_SZ | RRF_RT_REG_MULTI_SZ)?;
  let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
  Some(String::from_utf16_lossy(&units).trim_end_matches('\0').replace('\0', "\n"))
}

pub fn dword_value(root: HKEY, key: &str, value: &str) -> Option<u32> {
  let bytes = raw_value(root, key, value, RRF_RT_REG_DWORD)?;
  Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

pub fn binary_value(root: HKEY, key: &str, value: &str) -> Option<Vec<u8>> {
  raw_value(root, key, value, RRF_RT_REG_BINARY)
}

/// The value's bytes, of one of the `types`.
fn raw_value(root: HKEY, key: &str, value: &str, types: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
  let (key_w, value_w) = (wide(key), wide(value));
  let mut size = 0u32;
  // SAFETY: the first call only queries the size; the second writes into a buffer of that size.
  unsafe {
    let key_p = PCWSTR(key_w.as_ptr());
    let value_p = PCWSTR(value_w.as_ptr());
    RegGetValueW(root, key_p, value_p, types, None, None, Some(&mut size)).ok().ok()?;
    let mut buf = vec![0u8; size as usize];
    RegGetValueW(root, key_p, value_p, types, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)).ok().ok()?;
    buf.truncate(size as usize);
    Some(buf)
  }
}

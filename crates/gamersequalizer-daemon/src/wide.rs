//! NUL-terminated UTF-16 for Win32 calls that take a `PCWSTR`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

/// `s` as UTF-16 with the terminating NUL; keep the result alive while its pointer is in use.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
  s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

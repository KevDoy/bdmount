//! Runtime loader for `libdvdcss`.
//!
//! The library is GPL. It is opened with `dlopen` the same way `libmmbd` is,
//! and it is never linked into this MIT binary. CSS-scrambled VOBs are read
//! through it during `backup --region-free`. If it is not installed we stop
//! instead of writing scrambled sectors.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use libloading::Library;
use tracing::info;

const DVDCSS_SEEK_KEY: i32 = 1 << 1;
const DVDCSS_READ_DECRYPT: i32 = 1 << 0;
const SECTOR: usize = 2048;

type OpenFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type CloseFn = unsafe extern "C" fn(*mut c_void) -> i32;
type SeekFn = unsafe extern "C" fn(*mut c_void, i32, i32) -> i32;
type ReadFn = unsafe extern "C" fn(*mut c_void, *mut u8, i32, i32) -> i32;
type ErrorFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type ScrambledFn = unsafe extern "C" fn(*mut c_void) -> i32;

struct Api {
    open: OpenFn,
    close: CloseFn,
    seek: SeekFn,
    read: ReadFn,
    error: ErrorFn,
    is_scrambled: ScrambledFn,
}

pub struct Css {
    api: Api,
    handle: *mut c_void,
    _lib: Library,
}

pub fn available() -> bool {
    load_library().is_ok()
}

pub fn missing_library_message() -> String {
    "libdvdcss was not found, so CSS-scrambled VOBs cannot be decrypted \
     (refusing to write scrambled output). Install it with `brew install libdvdcss` \
     and retry, or set BDMOUNT_LIBDVDCSS to the library path."
        .into()
}

impl Css {
    pub fn open(device: &Path) -> Result<Self> {
        let lib = load_library()?;
        let api = load_api(&lib)?;
        let c = CString::new(device.to_string_lossy().as_bytes())
            .context("device path contains NUL")?;
        let handle = unsafe { (api.open)(c.as_ptr()) };
        if handle.is_null() {
            bail!("dvdcss_open({}) failed", device.display());
        }
        info!("libdvdcss opened {}", device.display());
        Ok(Self {
            api,
            handle,
            _lib: lib,
        })
    }

    pub fn is_scrambled(&self) -> Option<bool> {
        let r = unsafe { (self.api.is_scrambled)(self.handle) };
        match r {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// Read `count` logical sectors starting at `lba`. Unreadable sectors are
    /// zero-filled. `crack_key` asks libdvdcss to recover the title key.
    pub fn read_sectors(&mut self, lba: u64, count: usize, crack_key: bool) -> (Vec<u8>, u64) {
        let mut out = vec![0u8; count * SECTOR];
        let mut bad = 0u64;
        let mut i = 0usize;
        while i < count {
            let pos = lba + i as u64;
            let seek_flags = if i == 0 && crack_key {
                DVDCSS_SEEK_KEY
            } else {
                0
            };
            if self.seek(pos, seek_flags) < 0 {
                if bad == 0 {
                    tracing::warn!(
                        "libdvdcss seek to sector {pos} failed: {}",
                        self.last_error()
                    );
                }
                bad += 1;
                i += 1;
                continue;
            }
            let want = (count - i).min(32);
            let got = self.read_into(&mut out[i * SECTOR..(i + want) * SECTOR], want as i32);
            if got == want as i32 {
                i += want;
            } else if got > 0 {
                i += got as usize;
            } else {
                out[i * SECTOR..(i + 1) * SECTOR].fill(0);
                bad += 1;
                i += 1;
            }
        }
        (out, bad)
    }

    fn seek(&mut self, lba: u64, flags: i32) -> i32 {
        let Ok(block) = i32::try_from(lba) else {
            return -1;
        };
        unsafe { (self.api.seek)(self.handle, block, flags) }
    }

    fn read_into(&mut self, buf: &mut [u8], blocks: i32) -> i32 {
        unsafe { (self.api.read)(self.handle, buf.as_mut_ptr(), blocks, DVDCSS_READ_DECRYPT) }
    }

    fn last_error(&self) -> String {
        let p = unsafe { (self.api.error)(self.handle) };
        if p.is_null() {
            return "unknown libdvdcss error".into();
        }
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

impl Drop for Css {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.handle) };
    }
}

fn load_library() -> Result<Library> {
    if let Some(path) = std::env::var_os("BDMOUNT_LIBDVDCSS") {
        return unsafe { Library::new(&path) }
            .with_context(|| format!("dlopen {}", PathBuf::from(path).display()));
    }
    let names = [
        "libdvdcss.2.dylib",
        "libdvdcss.dylib",
        "libdvdcss.so.2",
        "libdvdcss.so",
        "/opt/homebrew/lib/libdvdcss.2.dylib",
        "/usr/local/lib/libdvdcss.2.dylib",
        "/opt/homebrew/lib/libdvdcss.dylib",
        "/usr/local/lib/libdvdcss.dylib",
        "/usr/lib/libdvdcss.so.2",
        "/usr/local/lib/libdvdcss.so.2",
    ];
    let mut last = None;
    for name in names {
        match unsafe { Library::new(name) } {
            Ok(lib) => return Ok(lib),
            Err(err) => last = Some(err),
        }
    }
    Err(anyhow::Error::from(
        last.unwrap_or_else(|| libloading::Error::DlOpenUnknown),
    ))
    .context(missing_library_message())
}

fn load_api(lib: &Library) -> Result<Api> {
    unsafe {
        Ok(Api {
            open: *sym(lib, b"dvdcss_open\0")?,
            close: *sym(lib, b"dvdcss_close\0")?,
            seek: *sym(lib, b"dvdcss_seek\0")?,
            read: *sym(lib, b"dvdcss_read\0")?,
            error: *sym(lib, b"dvdcss_error\0")?,
            is_scrambled: *sym(lib, b"dvdcss_is_scrambled\0")?,
        })
    }
}

unsafe fn sym<'a, T>(lib: &'a Library, name: &[u8]) -> Result<libloading::Symbol<'a, T>> {
    unsafe { lib.get(name) }.with_context(|| {
        format!(
            "libdvdcss is missing {}",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        )
    })
}

/// True when a 2048-byte DVD pack carries a PES scrambling-control field
/// other than 0. CSS leaves the pack header intact and sets those bits.
pub fn sector_is_css_scrambled(sector: &[u8]) -> bool {
    if sector.len() < 8 {
        return false;
    }
    let mut i = 0usize;
    if sector.len() >= 14 && sector.starts_with(&[0x00, 0x00, 0x01, 0xBA]) {
        if sector[4] & 0xC0 == 0x40 {
            let stuff = (sector[13] & 0x07) as usize;
            i = 14 + stuff;
        } else {
            i = 12;
        }
    }
    while i + 6 < sector.len() {
        if sector[i] != 0 || sector[i + 1] != 0 || sector[i + 2] != 1 {
            i += 1;
            continue;
        }
        let id = sector[i + 3];
        let len = u16::from_be_bytes([sector[i + 4], sector[i + 5]]) as usize;
        if id == 0xBA {
            i += 4;
            continue;
        }
        if id == 0xBB {
            i = i.saturating_add(6 + len);
            continue;
        }
        if id != 0xBE && id != 0xBF && i + 6 < sector.len() {
            let flags = sector[i + 6];
            if flags & 0xC0 == 0x80 && (flags >> 4) & 0x03 != 0 {
                return true;
            }
        }
        let step = 6 + len;
        if step == 0 {
            break;
        }
        i = i.saturating_add(step);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(scramble_bits: u8) -> Vec<u8> {
        let mut s = vec![0u8; 2048];
        s[0..4].copy_from_slice(&[0x00, 0x00, 0x01, 0xBA]);
        s[4] = 0x44;
        s[14..18].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0]);
        s[18..20].copy_from_slice(&8u16.to_be_bytes());
        s[20] = 0x80 | (scramble_bits << 4);
        s
    }

    #[test]
    fn pes_scrambling_bits_mark_css() {
        assert!(!sector_is_css_scrambled(&pack(0)));
        assert!(sector_is_css_scrambled(&pack(1)));
        assert!(!sector_is_css_scrambled(&[0u8; 16]));
    }

    #[test]
    fn missing_library_message_names_brew() {
        let msg = missing_library_message();
        assert!(msg.contains("brew install libdvdcss"));
        assert!(msg.contains("BDMOUNT_LIBDVDCSS"));
    }
}

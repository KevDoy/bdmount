//! Tell a DVD-Video tree from a Blu-ray tree.
//!
//! Used by `backup` only. Mounting still ignores DVD and CD media.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Result, bail};

use crate::rawudf::RawUdf;

pub const VMG_MAGIC: &[u8; 12] = b"DVDVIDEO-VMG";
pub const VTS_MAGIC: &[u8; 12] = b"DVDVIDEO-VTS";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscKind {
    BluRay,
    Dvd,
}

/// `vmg` is the first bytes of `VIDEO_TS/VIDEO_TS.IFO` when that file exists.
/// A DVD-Video volume wins when those bytes are `DVDVIDEO-VMG`; otherwise a
/// `BDMV/index.bdmv` tree is a Blu-ray.
pub fn classify_headers(vmg: Option<&[u8]>, has_bdmv_index: bool) -> Result<DiscKind> {
    if vmg.is_some_and(is_vmg_header) {
        return Ok(DiscKind::Dvd);
    }
    if has_bdmv_index {
        return Ok(DiscKind::BluRay);
    }
    bail!(
        "not a DVD (VIDEO_TS/VIDEO_TS.IFO starting with DVDVIDEO-VMG) or a Blu-ray (BDMV/index.bdmv)"
    )
}

pub fn is_vmg_header(bytes: &[u8]) -> bool {
    bytes.len() >= VMG_MAGIC.len() && &bytes[..VMG_MAGIC.len()] == VMG_MAGIC
}

pub fn is_vts_header(bytes: &[u8]) -> bool {
    bytes.len() >= VTS_MAGIC.len() && &bytes[..VTS_MAGIC.len()] == VTS_MAGIC
}

pub fn detect(source: &Path) -> Result<DiscKind> {
    if source.starts_with("/dev/") {
        detect_device(source)
    } else if source.is_dir() {
        detect_folder(source)
    } else {
        bail!("{} is not a disc folder or a raw device", source.display())
    }
}

fn detect_folder(source: &Path) -> Result<DiscKind> {
    let vmg = read_prefix(&source.join("VIDEO_TS").join("VIDEO_TS.IFO"), 12)
        .or_else(|| read_prefix(&source.join("VIDEO_TS.IFO"), 12));
    let has_bdmv = source.join("BDMV").join("index.bdmv").is_file()
        || (source
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("BDMV"))
            && source.join("index.bdmv").is_file());
    classify_headers(vmg.as_deref(), has_bdmv).map_err(|_| {
        anyhow::anyhow!(
            "{} is not a DVD (no VIDEO_TS/VIDEO_TS.IFO with DVDVIDEO-VMG) or a Blu-ray (no BDMV/index.bdmv)",
            source.display()
        )
    })
}

fn detect_device(source: &Path) -> Result<DiscKind> {
    let mut udf = RawUdf::open(source)?;
    let vmg = udf
        .read_at("VIDEO_TS/VIDEO_TS.IFO", 0, 12)
        .ok()
        .filter(|b| !b.is_empty());
    let has_bdmv = udf.has_bdmv();
    classify_headers(vmg.as_deref(), has_bdmv).map_err(|_| {
        anyhow::anyhow!(
            "{} is not a DVD (no VIDEO_TS/VIDEO_TS.IFO with DVDVIDEO-VMG) or a Blu-ray (no BDMV/index.bdmv)",
            source.display()
        )
    })
}

fn read_prefix(path: &Path, n: usize) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; n];
    let got = f.read(&mut buf).ok()?;
    buf.truncate(got);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dvd_header_beats_a_bdmv_flag() {
        assert_eq!(
            classify_headers(Some(b"DVDVIDEO-VMGrest"), true).unwrap(),
            DiscKind::Dvd
        );
    }

    #[test]
    fn bdmv_without_vmg_is_bluray() {
        assert_eq!(classify_headers(None, true).unwrap(), DiscKind::BluRay);
        assert_eq!(
            classify_headers(Some(b"DVDVIDEO-VTS"), true).unwrap(),
            DiscKind::BluRay
        );
    }

    #[test]
    fn vts_header_alone_is_not_a_dvd_volume() {
        let err = classify_headers(Some(b"DVDVIDEO-VTS"), false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("DVDVIDEO-VMG"), "{msg}");
        assert!(msg.contains("BDMV"), "{msg}");
    }

    #[test]
    fn short_or_empty_header_is_not_a_disc() {
        assert!(classify_headers(Some(b"DVD"), false).is_err());
        assert!(classify_headers(None, false).is_err());
    }
}

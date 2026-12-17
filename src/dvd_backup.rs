//! DVD-Video backup. Mounting never calls this.
//!
//! A plain backup is byte-for-byte. `--region-free` decrypts CSS through
//! `libdvdcss` (loaded at runtime), clears the VMG region mask, and patches
//! RCE commands that read `SPRM(20)`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tracing::warn;

use crate::dvd_region::{self, RceReport};
use crate::dvdcss::{self, Css};
use crate::isoimg;
use crate::rawudf::RawUdf;

#[derive(Debug, Clone)]
pub struct DvdOpts {
    pub region_free: bool,
    pub target_region: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct DvdReport {
    pub region_free: bool,
    pub mask_before: Option<u8>,
    pub spoof_sprm20: Option<u16>,
    pub rce_rewritten: usize,
    pub rce_nops: usize,
    pub css: bool,
    pub bad_sectors: u64,
    pub warnings: Vec<String>,
    /// Player region requested with `--dvd-region`, if any.
    target_region: Option<u8>,
}

pub struct DvdOutcome {
    pub files: usize,
    pub report: DvdReport,
}

pub fn print_report(report: &DvdReport) {
    if !report.region_free {
        println!("DVD backup is byte-for-byte (region locks left in place).");
        return;
    }
    if let Some(mask) = report.mask_before {
        println!("cleared DVD region mask (was {mask:#04x}) in VIDEO_TS.IFO and VIDEO_TS.BUP");
    }
    if let Some(spoof) = report.spoof_sprm20 {
        println!(
            "rewrote {} SPRM(20) read(s) as {spoof:#06x}; replaced {} wrong-region jump(s) with NOP",
            report.rce_rewritten, report.rce_nops
        );
    }
    if report.css {
        println!("decrypted CSS-scrambled VOBs with libdvdcss");
    }
    if report.bad_sectors > 0 {
        let msg = format!(
            "padded {} unreadable sector(s) with zeros (ARccOS/RipGuard or a damaged disc)",
            report.bad_sectors
        );
        warn!("{msg}");
        eprintln!("warning: {msg}");
    }
    for warning in &report.warnings {
        warn!("{warning}");
        eprintln!("warning: {warning}");
    }
}

pub fn run(source: &Path, dest: &Path, opts: &DvdOpts, iso: bool) -> Result<DvdOutcome> {
    if source.starts_with("/dev/") {
        run_device(source, dest, opts, iso)
    } else {
        run_folder(source, dest, opts, iso)
    }
}

enum Item {
    Folder { rel: String, src: PathBuf },
    Device { rel: String },
}

fn run_folder(source: &Path, dest: &Path, opts: &DvdOpts, iso: bool) -> Result<DvdOutcome> {
    let root = folder_root(source)?;
    let items = walk_folder(&root)?;
    let mut report = prepare_report(&items, opts, |rel| {
        let path = root.join(rel);
        let mut f = File::open(&path).ok()?;
        let mut buf = vec![0u8; 64 * 2048];
        let n = f.read(&mut buf).ok()?;
        buf.truncate(n);
        Some(buf)
    })?;
    let css = open_css_if_needed(source, &report)?;
    note_css_flag(css.as_ref(), &mut report);

    let staging = if iso { Some(temp_dir("dvd")?) } else { None };
    let out_root = staging.as_deref().unwrap_or(dest);
    if iso {
        if dest.exists() {
            bail!("destination {} already exists", dest.display());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
    } else {
        prepare_dir(source, out_root)?;
    }

    let result: Result<usize> = (|| {
        let mut files = 0usize;
        let mut css = css;
        for item in &items {
            let Item::Folder { rel, src } = item else {
                continue;
            };
            let target = out_root.join(rel);
            if src.is_dir() {
                fs::create_dir_all(&target)?;
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            write_one_file(
                src,
                &target,
                rel,
                opts.region_free,
                &mut report,
                css.as_mut(),
            )?;
            files += 1;
        }
        if let Some(stage) = &staging {
            isoimg::write_dvd_hybrid(stage, dest)?;
        }
        Ok(files)
    })();
    if let Some(stage) = &staging {
        let _ = fs::remove_dir_all(stage);
    }
    let files = result?;
    Ok(DvdOutcome { files, report })
}

fn run_device(source: &Path, dest: &Path, opts: &DvdOpts, iso: bool) -> Result<DvdOutcome> {
    let mut udf = RawUdf::open(source)?;
    let rels = walk_udf(&mut udf, "")?;
    let mut report = prepare_report(
        &rels
            .iter()
            .map(|r| Item::Device { rel: r.clone() })
            .collect::<Vec<_>>(),
        opts,
        |rel| {
            let size = udf.file_size(rel).ok()?;
            let n = (size as usize).min(64 * 2048);
            udf.read_at(rel, 0, n).ok()
        },
    )?;
    // Re-read the VMG from the device for the mask. prepare_report already
    // sampled VOB bytes; the mask read below uses the same UDF handle.
    if opts.region_free {
        if let Ok(bytes) = read_udf_all(&mut udf, "VIDEO_TS/VIDEO_TS.IFO") {
            apply_mask_choice(&bytes, opts, &mut report);
        }
    }
    let css = open_css_if_needed(source, &report)?;
    note_css_flag(css.as_ref(), &mut report);

    let staging = if iso { Some(temp_dir("dvd")?) } else { None };
    let out_root = staging.as_deref().unwrap_or(dest);
    if iso {
        if dest.exists() {
            bail!("destination {} already exists", dest.display());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
    } else {
        prepare_dir(source, out_root)?;
    }

    let result: Result<usize> = (|| {
        let mut files = 0usize;
        let mut css = css;
        for rel in &rels {
            let target = out_root.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let size = udf.file_size(rel).unwrap_or(0);
            if rel.ends_with('/') {
                fs::create_dir_all(&target)?;
                continue;
            }
            write_device_file(
                &mut udf,
                rel,
                &target,
                size,
                opts.region_free,
                &mut report,
                css.as_mut(),
            )?;
            files += 1;
        }
        if let Some(stage) = &staging {
            isoimg::write_dvd_hybrid(stage, dest)?;
        }
        Ok(files)
    })();
    if let Some(stage) = &staging {
        let _ = fs::remove_dir_all(stage);
    }
    Ok(DvdOutcome {
        files: result?,
        report,
    })
}

fn prepare_report<F>(items: &[Item], opts: &DvdOpts, mut read_head: F) -> Result<DvdReport>
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    let mut report = DvdReport {
        region_free: opts.region_free,
        mask_before: None,
        spoof_sprm20: None,
        rce_rewritten: 0,
        rce_nops: 0,
        css: false,
        bad_sectors: 0,
        warnings: Vec::new(),
        target_region: opts.target_region,
    };
    if !opts.region_free {
        return Ok(report);
    }
    let mut scrambled = false;
    for item in items {
        let rel = item_rel(item);
        if is_vob(rel) {
            if let Some(buf) = read_head(rel) {
                if buf.chunks(2048).any(dvdcss::sector_is_css_scrambled) {
                    scrambled = true;
                }
            }
        }
    }
    report.css = scrambled;
    if scrambled && !dvdcss::available() {
        bail!(dvdcss::missing_library_message());
    }
    Ok(report)
}

fn apply_mask_choice(vmg: &[u8], opts: &DvdOpts, report: &mut DvdReport) {
    match dvd_region::region_mask(vmg) {
        Ok(mask) => {
            let (spoof, warnings) = dvd_region::choose_sprm20(mask, opts.target_region);
            report.mask_before = Some(mask);
            report.spoof_sprm20 = Some(spoof);
            report.warnings.extend(warnings);
        }
        Err(err) => report
            .warnings
            .push(format!("VIDEO_TS.IFO has no DVDVIDEO-VMG header ({err:#})")),
    }
}

fn note_css_flag(css: Option<&Css>, report: &mut DvdReport) {
    // libdvdcss is authoritative when it can see the lead-in. A PES sample
    // that already looked scrambled still wins if the library is unsure.
    if let Some(flag) = css.and_then(Css::is_scrambled) {
        report.css = flag || report.css;
    } else if css.is_some() {
        report.css = true;
    }
}

fn open_css_if_needed(source: &Path, report: &DvdReport) -> Result<Option<Css>> {
    if !report.css {
        return Ok(None);
    }
    match open_for_css(source) {
        Ok(css) => Ok(Some(css)),
        Err(err) => bail!("{err:#}"),
    }
}

fn open_for_css(source: &Path) -> Result<Css> {
    if source.starts_with("/dev/") {
        return Css::open(source).or_else(|err| {
            let alt = toggle_raw(source);
            if alt != source {
                Css::open(&alt).map_err(|_| err)
            } else {
                Err(err)
            }
        });
    }
    #[cfg(target_os = "macos")]
    {
        let dev = volume_device(source).ok_or_else(|| {
            anyhow::anyhow!(
                "CSS-scrambled VOBs can only be decrypted from the optical disc \
                 (/dev/rdiskN or a mounted DVD volume), not from a copied folder"
            )
        })?;
        if !looks_optical(&dev) {
            bail!(
                "CSS-scrambled VOBs can only be decrypted from the optical disc \
                 ({}), not from a copied folder",
                dev.display()
            );
        }
        return Css::open(&dev).or_else(|_| Css::open(&toggle_raw(&dev)));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = source;
        bail!(
            "CSS decryption of a mounted folder needs macOS (F_LOG2PHYS) or a raw device path \
             such as /dev/sr0. Pass the device, or install libdvdcss and retry from the drive."
        );
    }
}

fn write_one_file(
    src: &Path,
    dest: &Path,
    rel: &str,
    region_free: bool,
    report: &mut DvdReport,
    css: Option<&mut Css>,
) -> Result<()> {
    if region_free && is_ifo_name(rel) {
        let bytes = fs::read(src).with_context(|| format!("read {}", src.display()))?;
        let patched = patch_ifo(rel, &bytes, report);
        fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
        return Ok(());
    }
    if region_free && is_vob(rel) {
        if let Some(css) = css {
            return copy_vob_file(src, dest, css, report);
        }
    }
    let mut input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut output = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    io::copy(&mut input, &mut output).with_context(|| format!("copy {}", rel))?;
    Ok(())
}

fn write_device_file(
    udf: &mut RawUdf,
    rel: &str,
    dest: &Path,
    size: u64,
    region_free: bool,
    report: &mut DvdReport,
    css: Option<&mut Css>,
) -> Result<()> {
    if region_free && is_ifo_name(rel) {
        let bytes = read_udf_all(udf, rel)?;
        let patched = patch_ifo(rel, &bytes, report);
        fs::write(dest, patched)?;
        return Ok(());
    }
    if region_free && is_vob(rel) {
        if let Some(css) = css {
            let extents = udf.file_extents(rel)?;
            if extents.is_empty() {
                let bytes = read_udf_all(udf, rel)?;
                fs::write(dest, bytes)?;
                return Ok(());
            }
            let mut out = File::create(dest)?;
            let mut first = true;
            for (abs, len) in extents {
                let (chunk, bad) = read_extent(css, abs, u64::from(len), first);
                first = false;
                report.bad_sectors += bad;
                out.write_all(&chunk)?;
            }
            return Ok(());
        }
    }
    let mut out = File::create(dest)?;
    let mut off = 0u64;
    while off < size {
        let n = ((size - off) as usize).min(1024 * 1024);
        let buf = udf.read_at(rel, off, n)?;
        if buf.is_empty() {
            break;
        }
        out.write_all(&buf)?;
        off += buf.len() as u64;
    }
    Ok(())
}

fn patch_ifo(rel: &str, bytes: &[u8], report: &mut DvdReport) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let vmg = is_vmg_name(rel);
    if vmg && report.spoof_sprm20.is_none() {
        apply_mask_choice(
            bytes,
            &DvdOpts {
                region_free: true,
                target_region: report.target_region,
            },
            report,
        );
    }
    let spoof = report.spoof_sprm20.unwrap_or(1);
    match dvd_region::patch_rce(&mut out, spoof) {
        Ok(rce) => merge_rce(report, rce),
        Err(err) => report.warnings.push(format!(
            "{rel}: left navigation commands unchanged ({err:#})"
        )),
    }
    if vmg && dvd_region::clear_region_mask(&mut out).is_err() {
        report
            .warnings
            .push(format!("{rel}: could not clear the region mask"));
    }
    out
}

fn merge_rce(report: &mut DvdReport, rce: RceReport) {
    report.rce_rewritten += rce.rewritten;
    report.rce_nops += rce.nops;
    report.warnings.extend(rce.warnings);
}

fn copy_vob_file(src: &Path, dest: &Path, css: &mut Css, report: &mut DvdReport) -> Result<()> {
    let runs = map_file_runs(src)?;
    let mut out = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut first = true;
    for (lba, len) in runs {
        let (chunk, bad) = read_extent(css, lba * 2048, len, first);
        first = false;
        report.bad_sectors += bad;
        out.write_all(&chunk)?;
    }
    Ok(())
}

fn read_extent(css: &mut Css, abs: u64, len: u64, crack_key: bool) -> (Vec<u8>, u64) {
    if len == 0 {
        return (Vec::new(), 0);
    }
    let skip = (abs % 2048) as usize;
    let lba = abs / 2048;
    let sectors = (skip as u64 + len).div_ceil(2048) as usize;
    let (data, bad) = css.read_sectors(lba, sectors, crack_key);
    let end = (skip + len as usize).min(data.len());
    let start = skip.min(end);
    (data[start..end].to_vec(), bad)
}

fn map_file_runs(src: &Path) -> Result<Vec<(u64, u64)>> {
    #[cfg(target_os = "macos")]
    {
        return map_file_runs_macos(src);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = src;
        bail!(
            "CSS decryption from a file needs the disc device on this system; pass /dev/rdiskN or /dev/sr0"
        );
    }
}

#[cfg(target_os = "macos")]
fn map_file_runs_macos(src: &Path) -> Result<Vec<(u64, u64)>> {
    let file = File::open(src)?;
    let size = file.metadata()?.len();
    let mut runs = Vec::new();
    let mut off = 0u64;
    while off < size {
        let (dev, contig) = log2phys(&file, i64::try_from(off).unwrap_or(i64::MAX))?;
        if dev % 2048 != 0 {
            bail!("{} is not aligned to a DVD sector", src.display());
        }
        if contig == 0 {
            bail!("could not map {} to disc sectors", src.display());
        }
        let n = contig.min(size - off);
        runs.push((dev / 2048, n));
        off += n;
    }
    Ok(runs)
}

#[cfg(target_os = "macos")]
fn log2phys(file: &File, offset: i64) -> Result<(u64, u64)> {
    #[repr(C)]
    struct Log2Phys {
        flags: u32,
        _pad: u32,
        contigbytes: i64,
        devoffset: i64,
    }
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    if unsafe { libc::lseek(fd, offset, libc::SEEK_SET) } < 0 {
        bail!("lseek failed");
    }
    let mut info = Log2Phys {
        flags: 0,
        _pad: 0,
        contigbytes: 0,
        devoffset: 0,
    };
    const F_LOG2PHYS: libc::c_int = 49;
    let rc = unsafe { libc::fcntl(fd, F_LOG2PHYS, &mut info as *mut Log2Phys) };
    if rc != 0 {
        bail!("F_LOG2PHYS failed");
    }
    Ok((info.devoffset as u64, info.contigbytes as u64))
}

#[cfg(target_os = "macos")]
fn volume_device(path: &Path) -> Option<PathBuf> {
    use std::ffi::CString;
    let c = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(st.f_mntfromname.as_ptr()) };
    let s = name.to_string_lossy();
    if s.starts_with("/dev/") {
        Some(PathBuf::from(s.as_ref()))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn looks_optical(dev: &Path) -> bool {
    let Some(name) = dev.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let bsd = name.trim_start_matches('r');
    let Some(whole) =
        crate::rawudf::bsd_whole_disk(bsd).or_else(|| crate::rawudf::bsd_whole_disk(name))
    else {
        return false;
    };
    matches!(
        crate::da::optical_class_for_bsd(&whole),
        crate::da::OpticalClass::Dvd
            | crate::da::OpticalClass::Cd
            | crate::da::OpticalClass::BluRay
    )
}

fn toggle_raw(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return path.to_path_buf();
    };
    let flipped = if let Some(rest) = name.strip_prefix('r') {
        rest.to_string()
    } else {
        format!("r{name}")
    };
    path.with_file_name(flipped)
}

fn folder_root(source: &Path) -> Result<PathBuf> {
    if source.join("VIDEO_TS").join("VIDEO_TS.IFO").is_file() {
        return Ok(source.to_path_buf());
    }
    if source.join("VIDEO_TS.IFO").is_file() {
        return Ok(source.to_path_buf());
    }
    bail!("{} has no VIDEO_TS/VIDEO_TS.IFO", source.display())
}

fn walk_folder(root: &Path) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    let prefix = if root.join("VIDEO_TS.IFO").is_file() && !root.join("VIDEO_TS").is_dir() {
        Some("VIDEO_TS".to_string())
    } else {
        None
    };
    walk_dir(root, prefix.as_deref().unwrap_or(""), &mut items)?;
    Ok(items)
}

fn walk_dir(dir: &Path, rel: &str, items: &mut Vec<Item>) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let child_rel = if rel.is_empty() {
            name.into_owned()
        } else {
            format!("{rel}/{}", name)
        };
        let path = ent.path();
        let ft = ent.file_type()?;
        if ft.is_dir() {
            items.push(Item::Folder {
                rel: child_rel.clone(),
                src: path.clone(),
            });
            walk_dir(&path, &child_rel, items)?;
        } else if ft.is_file() {
            items.push(Item::Folder {
                rel: child_rel,
                src: path,
            });
        }
    }
    Ok(())
}

fn walk_udf(udf: &mut RawUdf, rel: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let entries = udf.list_dir(rel)?;
    for ent in entries {
        if ent.name.starts_with('.') || ent.name.contains('\0') {
            continue;
        }
        let child = if rel.is_empty() {
            ent.name.clone()
        } else {
            format!("{rel}/{}", ent.name)
        };
        if ent.is_directory {
            out.extend(walk_udf(udf, &child)?);
        } else {
            out.push(child);
        }
    }
    Ok(out)
}

fn read_udf_all(udf: &mut RawUdf, rel: &str) -> Result<Vec<u8>> {
    let size = udf.file_size(rel)?;
    if size > 32 * 1024 * 1024 {
        bail!("{rel} is too large to be an IFO");
    }
    udf.read_at(rel, 0, size as usize)
}

fn item_rel(item: &Item) -> &str {
    match item {
        Item::Folder { rel, .. } | Item::Device { rel } => rel,
    }
}

fn is_vob(rel: &str) -> bool {
    rel.rsplit('/')
        .next()
        .is_some_and(|n| n.to_ascii_uppercase().ends_with(".VOB"))
}

fn is_ifo_name(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let upper = name.to_ascii_uppercase();
    upper.ends_with(".IFO") || upper.ends_with(".BUP")
}

fn is_vmg_name(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_uppercase();
    name == "VIDEO_TS.IFO" || name == "VIDEO_TS.BUP"
}

fn prepare_dir(source: &Path, dest: &Path) -> Result<()> {
    if let (Ok(dest_c), Ok(src_c)) = (dest.canonicalize(), source.canonicalize())
        && dest_c.starts_with(&src_c)
    {
        bail!(
            "destination {} is inside {}",
            dest.display(),
            source.display()
        );
    }
    if dest.exists() {
        if !dest.is_dir() {
            bail!("destination {} is not a directory", dest.display());
        }
        if dest.read_dir()?.next().is_some() {
            bail!("destination {} is not empty", dest.display());
        }
    } else {
        fs::create_dir_all(dest)?;
    }
    Ok(())
}

fn temp_dir(kind: &str) -> Result<PathBuf> {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!("bdmount-{kind}-{n}"));
    fs::create_dir_all(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{self, BackupOptions};
    use crate::dvd_region::REGION_BYTE;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(kind: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bdmount-dvd-{kind}-{n}"))
    }

    fn write_disc(root: &Path, ifo: &[u8], vob: &[u8]) {
        fs::create_dir_all(root.join("VIDEO_TS")).unwrap();
        fs::write(root.join("VIDEO_TS/VIDEO_TS.IFO"), ifo).unwrap();
        fs::write(root.join("VIDEO_TS/VIDEO_TS.BUP"), ifo).unwrap();
        fs::write(root.join("VIDEO_TS/VTS_01_1.VOB"), vob).unwrap();
    }

    fn plain_ifo() -> Vec<u8> {
        let mut ifo = vec![0u8; 0x100];
        ifo[..12].copy_from_slice(b"DVDVIDEO-VMG");
        ifo[REGION_BYTE] = 0xFE;
        ifo
    }

    #[test]
    fn plain_backup_keeps_the_region_byte() {
        let root = scratch("plain-src");
        let dest = scratch("plain-dst");
        write_disc(&root, &plain_ifo(), b"vob-bytes");
        let report = backup::run(&root, &dest, &BackupOptions::default()).unwrap();
        assert!(report.dvd.is_some());
        assert!(!report.iso);
        assert_eq!(
            fs::read(dest.join("VIDEO_TS/VIDEO_TS.IFO")).unwrap()[REGION_BYTE],
            0xFE
        );
        assert_eq!(
            fs::read(dest.join("VIDEO_TS/VIDEO_TS.BUP")).unwrap()[REGION_BYTE],
            0xFE
        );
        assert_eq!(
            fs::read(dest.join("VIDEO_TS/VTS_01_1.VOB")).unwrap(),
            b"vob-bytes"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn region_free_clears_mask_without_css_when_vob_is_plain() {
        let root = scratch("free-src");
        let dest = scratch("free-dst");
        let mut vob = vec![0u8; 2048];
        vob[0..4].copy_from_slice(&[0x00, 0x00, 0x01, 0xBA]);
        vob[4] = 0x44;
        vob[14..18].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0]);
        vob[18..20].copy_from_slice(&8u16.to_be_bytes());
        vob[20] = 0x80;
        write_disc(&root, &plain_ifo(), &vob);
        let report = backup::run(
            &root,
            &dest,
            &BackupOptions {
                dvd_region_free: true,
                ..BackupOptions::default()
            },
        )
        .unwrap();
        let dvd = report.dvd.unwrap();
        assert!(dvd.region_free);
        assert_eq!(dvd.mask_before, Some(0xFE));
        assert_eq!(dvd.spoof_sprm20, Some(1));
        assert!(!dvd.css);
        assert_eq!(
            fs::read(dest.join("VIDEO_TS/VIDEO_TS.IFO")).unwrap()[REGION_BYTE],
            0
        );
        assert_eq!(
            fs::read(dest.join("VIDEO_TS/VIDEO_TS.BUP")).unwrap()[REGION_BYTE],
            0
        );
        assert_eq!(fs::read(dest.join("VIDEO_TS/VTS_01_1.VOB")).unwrap(), vob);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn region_free_refuses_scrambled_output_without_libdvdcss() {
        if dvdcss::available() {
            return;
        }
        let root = scratch("css-src");
        let dest = scratch("css-dst");
        let mut vob = vec![0u8; 2048];
        vob[0..4].copy_from_slice(&[0x00, 0x00, 0x01, 0xBA]);
        vob[4] = 0x44;
        vob[14..18].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0]);
        vob[18..20].copy_from_slice(&8u16.to_be_bytes());
        vob[20] = 0x90;
        write_disc(&root, &plain_ifo(), &vob);
        let err = backup::run(
            &root,
            &dest,
            &BackupOptions {
                dvd_region_free: true,
                ..BackupOptions::default()
            },
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("brew install libdvdcss"), "{msg}");
        assert!(!dest.exists(), "scrambled output must not be written");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn dvd_iso_without_hdiutil_does_not_write_a_file() {
        let root = scratch("iso-src");
        let dest = scratch("iso-out").with_extension("iso");
        write_disc(&root, &plain_ifo(), b"vob-bytes");
        let err = backup::run(
            &root,
            &dest,
            &BackupOptions {
                iso: true,
                ..BackupOptions::default()
            },
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hdiutil"), "{msg}");
        assert!(msg.contains("macOS"), "{msg}");
        assert!(!dest.exists());
        let _ = fs::remove_dir_all(&root);
    }
}

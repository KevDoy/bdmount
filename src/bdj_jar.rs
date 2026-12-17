//! Patch BD-J JARs: constant-pool rewrites, region config files, and signatures.
//!
//! A modified JAR cannot be re-signed with the studio key. `Strip` drops
//! `SIG-BD00.SF` / `*.RSA` so software players (VLC, libbluray) still load it.
//! `Rebuild` writes a new manifest and `SIG-BD00.SF` (`BDJ-Signature-Version: 1.0`)
//! and keeps `app.discroot.crt`, but the cryptographic signature will not verify
//! on a hardware player.

use std::io::{Cursor, Read, Write};

use sha1::{Digest, Sha1};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use clap::ValueEnum;

use crate::classfile::{self, ClassError};
use crate::movie_object::Region;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum SignatureMode {
    /// Remove signature files. Software players ignore them.
    #[default]
    Strip,
    /// Rebuild `MANIFEST.MF` and `SIG-BD00.SF`. The `.RSA` block is dropped.
    Rebuild,
}

#[derive(Debug, Clone)]
pub struct JarOptions {
    pub region: Region,
    /// PSR 19 value. `None` leaves country checks to the real register.
    pub country: Option<u16>,
    pub signatures: SignatureMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JarReport {
    pub classes_seen: usize,
    pub classes_rewritten: usize,
    pub utf8_replaced: usize,
    pub config_files: usize,
    pub unparseable_classes: usize,
    pub signed: bool,
    pub shim_added: bool,
}

impl JarReport {
    pub fn clean(&self) -> bool {
        self.unparseable_classes == 0 && (self.classes_rewritten > 0 || self.config_files > 0)
    }
}

#[derive(Debug)]
pub enum JarError {
    NotZip,
    Io(std::io::Error),
    Zip(zip::result::ZipError),
}

impl std::fmt::Display for JarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JarError::NotZip => write!(f, "not a zip/JAR"),
            JarError::Io(e) => write!(f, "{e}"),
            JarError::Zip(e) => write!(f, "{e}"),
        }
    }
}

const CONFIG_NAMES: &[&str] = &[
    "fp_config.txt",
    "playbackconfig.xml",
    "projectsettings.xml",
    "settings.xml",
    "startup.properties",
    "bdlive.properties",
];

pub fn is_config_name(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    CONFIG_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

fn is_crypto_signature(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let upper = name.to_ascii_uppercase();
    upper.ends_with(".SF")
        || upper.ends_with(".RSA")
        || upper.ends_with(".DSA")
        || upper.starts_with("SIG-BD")
}

pub fn is_signature_entry(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let upper = name.to_ascii_uppercase();
    upper.ends_with(".SF")
        || upper.ends_with(".RSA")
        || upper.ends_with(".DSA")
        || upper.starts_with("SIG-BD")
        || upper == "MANIFEST.MF"
}

pub fn patch_config(text: &str, region: Region) -> Option<String> {
    let mut changed = false;
    let mut out = String::new();
    for line in split_keep_ends(text) {
        let patched = patch_config_line(&line, region);
        if patched != line {
            changed = true;
        }
        out.push_str(&patched);
    }
    changed.then_some(out)
}

fn split_keep_ends(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            lines.push(text[start..=i].to_string());
            start = i + 1;
        }
        i += 1;
    }
    if start < text.len() {
        lines.push(text[start..].to_string());
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn patch_config_line(line: &str, region: Region) -> String {
    let trimmed = line.trim_start_matches('\u{feff}');
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = strip_key(&lower, "regioncheckrequired") {
        let value = value_of(rest);
        if is_truthy(value) {
            return replace_value(line, "false");
        }
    }
    if let Some(rest) = strip_key(&lower, "regioncodetocheckfor") {
        let value = value_of(rest);
        let replacement = if value.chars().all(|c| c.is_ascii_digit()) && !value.is_empty() {
            region.value().to_string()
        } else {
            region.to_string()
        };
        return replace_value(line, &replacement);
    }
    line.to_string()
}

fn strip_key<'a>(lower_line: &'a str, key: &str) -> Option<&'a str> {
    let core = lower_line.trim_start().trim_start_matches('<').trim_start();
    let core = core.strip_prefix(key)?;
    let core = core.trim_start();
    if core.starts_with('=') || core.starts_with(':') || core.starts_with('>') {
        Some(core)
    } else {
        None
    }
}

fn value_of(rest: &str) -> &str {
    let rest = rest.trim_start_matches(['=', ':', '>']).trim();
    let end = rest.find(['<', '\r', '\n']).unwrap_or(rest.len());
    rest[..end].trim()
}

fn is_truthy(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1")
}

fn replace_value(line: &str, new_value: &str) -> String {
    let bytes = line.as_bytes();
    let mut split = None;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'=' || *b == b':' || *b == b'>' {
            split = Some(i);
            break;
        }
    }
    let Some(i) = split else {
        return line.to_string();
    };
    let mut end = i + 1;
    while end < bytes.len() && bytes[end] == b' ' {
        end += 1;
    }
    let value_end = line[end..]
        .find(['<', '\r', '\n'])
        .map(|n| end + n)
        .unwrap_or(line.len());
    let mut out = String::new();
    out.push_str(&line[..end]);
    out.push_str(new_value);
    out.push_str(&line[value_end..]);
    out
}

pub fn patch_jar(bytes: &[u8], opts: &JarOptions) -> Result<(Vec<u8>, JarReport), JarError> {
    if bytes.len() < 4 || &bytes[0..2] != b"PK" {
        return Err(JarError::NotZip);
    }
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(JarError::Zip)?;
    let mut entries: Vec<(String, Vec<u8>, CompressionMethod)> = Vec::new();
    let mut report = JarReport {
        classes_seen: 0,
        classes_rewritten: 0,
        utf8_replaced: 0,
        config_files: 0,
        unparseable_classes: 0,
        signed: false,
        shim_added: false,
    };
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(JarError::Zip)?;
        let name = file.name().replace('\\', "/");
        if name.ends_with('/') {
            continue;
        }
        if is_crypto_signature(&name) {
            report.signed = true;
        }
        let method = file.compression();
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(JarError::Io)?;
        entries.push((name, data, method));
    }

    let shim = classfile::shim_class(opts.region.value(), opts.country);
    let mut saw_shim = false;
    for (name, data, _) in &mut entries {
        if name.ends_with('/') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".class") {
            report.classes_seen += 1;
            if lower.ends_with("com/z/v.class") {
                *data = shim.clone();
                saw_shim = true;
                continue;
            }
            match classfile::rewrite_register_access(data) {
                Ok(rewritten) => {
                    if rewritten.replaced > 0 {
                        report.classes_rewritten += 1;
                        report.utf8_replaced += rewritten.replaced;
                        *data = rewritten.bytes;
                    }
                }
                Err(ClassError::BadMagic) => {}
                Err(_) => report.unparseable_classes += 1,
            }
        } else if is_config_name(name) {
            if let Ok(text) = std::str::from_utf8(data) {
                if let Some(patched) = patch_config(text, opts.region) {
                    *data = patched.into_bytes();
                    report.config_files += 1;
                }
            }
        }
    }
    if !saw_shim && report.classes_rewritten > 0 {
        entries.push(("com/z/v.class".into(), shim, CompressionMethod::Deflated));
        report.shim_added = true;
    }

    let payload: Vec<(String, Vec<u8>)> = entries
        .into_iter()
        .filter(|(name, _, _)| keep_entry(name, opts.signatures))
        .map(|(name, data, _)| (name, data))
        .collect();

    let payload = match opts.signatures {
        SignatureMode::Strip => payload,
        SignatureMode::Rebuild => {
            let (manifest, sf) = signature_files(&payload);
            let mut with_sig = payload;
            with_sig.push(("META-INF/MANIFEST.MF".into(), manifest));
            with_sig.push(("META-INF/SIG-BD00.SF".into(), sf));
            with_sig
        }
    };

    let bytes = write_zip(&payload).map_err(JarError::Zip)?;
    Ok((bytes, report))
}

fn keep_entry(name: &str, mode: SignatureMode) -> bool {
    let upper = name.to_ascii_uppercase();
    let base = upper.rsplit('/').next().unwrap_or(&upper);
    if base == "APP.DISCROOT.CRT" {
        return true;
    }
    match mode {
        SignatureMode::Strip => {
            !(base == "MANIFEST.MF"
                || base.ends_with(".SF")
                || base.ends_with(".RSA")
                || base.ends_with(".DSA")
                || base.starts_with("SIG-BD"))
        }
        SignatureMode::Rebuild => {
            !(base == "MANIFEST.MF"
                || base.ends_with(".SF")
                || base.ends_with(".RSA")
                || base.ends_with(".DSA")
                || base.starts_with("SIG-BD"))
        }
    }
}

fn signature_files(entries: &[(String, Vec<u8>)]) -> (Vec<u8>, Vec<u8>) {
    let mut sections = Vec::new();
    for (name, data) in entries {
        if name.starts_with("META-INF/") && is_signature_entry(name) {
            continue;
        }
        let digest = sha1_b64(data);
        sections.push(format!("Name: {name}\r\nSHA1-Digest: {digest}\r\n\r\n"));
    }
    let main = "Manifest-Version: 1.0\r\nBDJ-Signature-Version: 1.0\r\n\r\n";
    let mut manifest = main.to_string();
    for section in &sections {
        manifest.push_str(section);
    }
    let manifest_digest = sha1_b64(manifest.as_bytes());
    let mut sf = format!(
        "Signature-Version: 1.0\r\nBDJ-Signature-Version: 1.0\r\nSHA1-Digest-Manifest: {manifest_digest}\r\n\r\n"
    );
    for section in &sections {
        let digest = sha1_b64(section.as_bytes());
        let name = section
            .lines()
            .next()
            .unwrap_or("Name: ")
            .trim_end_matches('\r');
        sf.push_str(name);
        sf.push_str("\r\nSHA1-Digest: ");
        sf.push_str(&digest);
        sf.push_str("\r\n\r\n");
    }
    (manifest.into_bytes(), sf.into_bytes())
}

fn sha1_b64(data: &[u8]) -> String {
    b64(&Sha1::digest(data))
}

fn b64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    if i < data.len() {
        let left = data.len() - i;
        let mut n = (data[i] as u32) << 16;
        if left == 2 {
            n |= (data[i + 1] as u32) << 8;
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if left == 2 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        } else {
            out.push('=');
            out.push('=');
        }
    }
    out
}

fn write_zip(entries: &[(String, Vec<u8>)]) -> Result<Vec<u8>, zip::result::ZipError> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, data) in entries {
        writer.start_file(name.as_str(), opts)?;
        writer.write_all(data)?;
    }
    let cursor = writer.finish()?;
    Ok(cursor.into_inner())
}

pub fn country_psr(country: &str) -> Option<u16> {
    let b = country.as_bytes();
    if b.len() == 2 && b.iter().all(|c| c.is_ascii_uppercase()) {
        Some(u16::from_be_bytes([b[0], b[1]]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classfile::{self, utf8_strings};

    fn sample_jar() -> Vec<u8> {
        let class = classfile::class_with_utf8(&[
            b"org/bluray/system/RegisterAccess",
            b"()Lorg/bluray/system/RegisterAccess;",
        ]);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("com/studio/Main.class", opts).unwrap();
        writer.write_all(&class).unwrap();
        writer.start_file("fp_config.txt", opts).unwrap();
        writer
            .write_all(b"RegionCheckRequired=true\r\nRegionCodeToCheckFor=B\r\n")
            .unwrap();
        writer.start_file("META-INF/MANIFEST.MF", opts).unwrap();
        writer.write_all(b"Manifest-Version: 1.0\r\n").unwrap();
        writer.start_file("META-INF/SIG-BD00.SF", opts).unwrap();
        writer.write_all(b"Signature-Version: 1.0\r\n").unwrap();
        writer.start_file("META-INF/SIG-BD00.RSA", opts).unwrap();
        writer.write_all(b"not-a-real-signature").unwrap();
        writer.start_file("app.discroot.crt", opts).unwrap();
        writer.write_all(b"CERT").unwrap();
        writer.finish().unwrap().into_inner()
    }

    fn read_zip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).unwrap();
            let name = file.name().to_string();
            let mut data = Vec::new();
            file.read_to_end(&mut data).unwrap();
            out.push((name, data));
        }
        out
    }

    #[test]
    fn patches_class_config_and_strips_signatures() {
        let opts = JarOptions {
            region: Region::A,
            country: Some(0x5553),
            signatures: SignatureMode::Strip,
        };
        let (bytes, report) = patch_jar(&sample_jar(), &opts).unwrap();
        assert!(report.clean());
        assert!(report.signed);
        assert_eq!(report.classes_rewritten, 1);
        assert_eq!(report.config_files, 1);
        let files = read_zip(&bytes);
        let class = files
            .iter()
            .find(|(n, _)| n.ends_with("Main.class"))
            .unwrap();
        let strings = utf8_strings(&class.1).unwrap();
        assert!(strings.iter().any(|s| s == b"com/z/v"));
        assert!(strings.iter().any(|s| s == b"()Lcom/z/v;"));
        let config = files.iter().find(|(n, _)| n == "fp_config.txt").unwrap();
        let text = String::from_utf8(config.1.clone()).unwrap();
        assert!(text.contains("RegionCheckRequired=false"));
        assert!(text.contains("RegionCodeToCheckFor=A"));
        assert!(files.iter().any(|(n, data)| {
            n == "com/z/v.class"
                && utf8_strings(data)
                    .unwrap()
                    .iter()
                    .any(|s| s == b"org/bluray/system/RegisterAccess")
        }));
        assert!(
            files
                .iter()
                .any(|(n, data)| n == "app.discroot.crt" && data == b"CERT")
        );
        assert!(files.iter().all(
            |(n, _)| !n.to_ascii_uppercase().contains("SIG-BD") && !n.ends_with("MANIFEST.MF")
        ));
    }

    #[test]
    fn rebuilds_bdj_signature_files() {
        let opts = JarOptions {
            region: Region::C,
            country: None,
            signatures: SignatureMode::Rebuild,
        };
        let (bytes, report) = patch_jar(&sample_jar(), &opts).unwrap();
        assert!(report.signed);
        let files = read_zip(&bytes);
        let manifest = files
            .iter()
            .find(|(n, _)| n == "META-INF/MANIFEST.MF")
            .unwrap();
        let sf = files
            .iter()
            .find(|(n, _)| n == "META-INF/SIG-BD00.SF")
            .unwrap();
        let manifest = String::from_utf8(manifest.1.clone()).unwrap();
        let sf = String::from_utf8(sf.1.clone()).unwrap();
        assert!(manifest.contains("BDJ-Signature-Version: 1.0"));
        assert!(manifest.contains("SHA1-Digest:"));
        assert!(sf.contains("BDJ-Signature-Version: 1.0"));
        assert!(sf.contains("SHA1-Digest-Manifest:"));
        assert!(files.iter().any(|(n, _)| n == "app.discroot.crt"));
        assert!(files.iter().all(|(n, _)| !n.ends_with(".RSA")));
        let config = String::from_utf8(
            files
                .iter()
                .find(|(n, _)| n == "fp_config.txt")
                .unwrap()
                .1
                .clone(),
        )
        .unwrap();
        assert!(
            config.contains("RegionCodeToCheckFor=4") || config.contains("RegionCodeToCheckFor=C")
        );
    }

    #[test]
    fn xml_region_check_is_cleared() {
        let xml = "<RegionCheckRequired>true</RegionCheckRequired>\n<RegionCodeToCheckFor>2</RegionCodeToCheckFor>\n";
        let patched = patch_config(xml, Region::C).unwrap();
        assert!(patched.contains(">false<"));
        assert!(!patched.contains(">2<"));
        assert!(patched.contains(">4<"));
    }
}

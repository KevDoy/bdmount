//! BD-J patch, then a region-free HDMV fallback when that patch is not clean.
//!
//! The ladder is for a full-disc backup (and the mounted view):
//! 1. Best-effort JAR rewrite so the original BD-J menus still run.
//! 2. If the classes look obfuscated, or the user asked for a hardware-safe
//!    disc, drop BD-J and `/AACS` and write a generated `index.bdmv` plus
//!    `MovieObject.bdmv` that only plays the original playlists.

use std::collections::HashMap;
use std::path::{Component, Path};

use anyhow::Result;
use clap::ValueEnum;

use crate::bdj_jar::{self, JarOptions, JarReport, SignatureMode};
use crate::classfile::{self, ClassError};
use crate::disc::{DiscTree, Node, NodeId};
use crate::hdmv_fallback::{self, FallbackDisc, FallbackKind, PlaylistRef};
use crate::movie_object::Region;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum BdjMode {
    /// Leave BD-J bytes alone.
    #[default]
    Off,
    /// Rewrite JARs and config files. Do not fall back unless asked.
    Patch,
    /// Patch when it is clean; otherwise use the HDMV fallback.
    Auto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum FallbackMode {
    #[default]
    Off,
    /// Auto-play the main playlist and list the other feature playlists.
    Direct,
    /// One HDMV title per playlist, Top Menu jumps to title 1.
    Menu,
    /// Use `direct` when BD-J cannot be patched cleanly.
    Auto,
}

#[derive(Debug, Clone)]
pub struct RegionFreeOptions {
    pub region: Region,
    pub country: Option<String>,
    pub bdj: BdjMode,
    pub signatures: SignatureMode,
    pub fallback: FallbackMode,
}

impl RegionFreeOptions {
    pub fn enabled(&self) -> bool {
        self.bdj != BdjMode::Off || self.fallback != FallbackMode::Off
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LadderAction {
    None,
    BdjPatch,
    HdmvDirect,
    HdmvMenu,
}

#[derive(Debug, Clone)]
pub struct LadderReport {
    pub action: LadderAction,
    pub jars: Vec<JarReport>,
    pub unpacked_classes: usize,
    pub warnings: Vec<String>,
    pub main_playlist: Option<u16>,
}

pub fn apply<F>(tree: &mut DiscTree, opts: &RegionFreeOptions, mut read: F) -> LadderReport
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    if !opts.enabled() {
        return LadderReport {
            action: LadderAction::None,
            jars: Vec::new(),
            unpacked_classes: 0,
            warnings: Vec::new(),
            main_playlist: None,
        };
    }
    let force = matches!(opts.fallback, FallbackMode::Direct | FallbackMode::Menu);
    let mut warnings = Vec::new();
    let mut jars = Vec::new();
    let mut unpacked_classes = 0usize;
    let mut loose_config = 0usize;
    let mut signed = false;
    if !force && matches!(opts.bdj, BdjMode::Patch | BdjMode::Auto) {
        let patched = patch_bdj(tree, opts, &mut read);
        warnings.extend(patched.warnings);
        jars = patched.jars;
        unpacked_classes = patched.unpacked_classes;
        loose_config = patched.loose_config;
        signed = patched.signed;
    }
    let clean = jars.iter().any(|j| j.clean()) || unpacked_classes > 0 || loose_config > 0;
    let bdj_present =
        jars.iter().any(|j| j.classes_seen > 0) || unpacked_classes > 0 || tree_has_bdj_dir(tree);
    let use_fallback = match opts.fallback {
        FallbackMode::Direct | FallbackMode::Menu => true,
        FallbackMode::Auto => bdj_present && !clean,
        FallbackMode::Off => false,
    };
    if !use_fallback && signed {
        warnings.push(signature_warning(opts.signatures));
    }
    if use_fallback {
        let kind = match opts.fallback {
            FallbackMode::Menu => FallbackKind::Menu,
            _ => FallbackKind::Direct,
        };
        let disc = apply_fallback(tree, kind, &mut read);
        warnings.push(fallback_warning(kind, disc.main_playlist));
        if !clean && matches!(opts.bdj, BdjMode::Patch | BdjMode::Auto) && !force {
            warnings.insert(
                0,
                "BD-J region checks could not be patched cleanly, so this backup uses the region-free HDMV fallback.".into(),
            );
        }
        return LadderReport {
            action: match kind {
                FallbackKind::Direct => LadderAction::HdmvDirect,
                FallbackKind::Menu => LadderAction::HdmvMenu,
            },
            jars,
            unpacked_classes,
            warnings,
            main_playlist: Some(disc.main_playlist),
        };
    }
    if matches!(opts.bdj, BdjMode::Patch | BdjMode::Auto) && bdj_present && !clean {
        warnings.push(
            "BD-J on this disc looks obfuscated or does not reference org.bluray.system.RegisterAccess, so Java region checks were not patched.".into(),
        );
    }
    LadderReport {
        action: if clean {
            LadderAction::BdjPatch
        } else {
            LadderAction::None
        },
        jars,
        unpacked_classes,
        warnings,
        main_playlist: None,
    }
}

pub fn print_ladder(report: &LadderReport) {
    match report.action {
        LadderAction::BdjPatch => {
            let classes = report.jars.iter().map(|j| j.classes_rewritten).sum::<usize>() + report.unpacked_classes;
            println!("BD-J region/country checks rewritten in {classes} class file(s); original menus kept.");
        }
        LadderAction::HdmvDirect => {
            println!(
                "region-free HDMV fallback: direct play of playlist {:05}",
                report.main_playlist.unwrap_or(0)
            );
        }
        LadderAction::HdmvMenu => println!("region-free HDMV fallback: one title per playlist."),
        LadderAction::None => {}
    }
    for warning in &report.warnings {
        tracing::warn!("{warning}");
        eprintln!("warning: {warning}");
    }
}

struct PatchOut {
    jars: Vec<JarReport>,
    unpacked_classes: usize,
    loose_config: usize,
    signed: bool,
    warnings: Vec<String>,
}

fn patch_bdj<F>(tree: &mut DiscTree, opts: &RegionFreeOptions, read: &mut F) -> PatchOut
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let jar_opts = JarOptions {
        region: opts.region,
        country: opts.country.as_deref().and_then(bdj_jar::country_psr),
        signatures: opts.signatures,
    };
    let mut jars = Vec::new();
    let mut warnings = Vec::new();
    let mut signed = false;
    let mut loose_config = 0usize;
    let jar_ids: Vec<NodeId> = tree
        .iter()
        .filter(|n| !n.is_dir() && is_jar_path(&tree.relative_path(n)))
        .map(|n| n.id)
        .collect();
    for id in jar_ids {
        let Some(node) = tree.get(id).cloned() else {
            continue;
        };
        let path = display(tree, &node);
        let bytes = match read_capped(&node, read) {
            Ok(b) => b,
            Err(err) => {
                warnings.push(format!("could not read {path}: {err:#}"));
                continue;
            }
        };
        match bdj_jar::patch_jar(&bytes, &jar_opts) {
            Ok((patched, report)) => {
                if report.signed {
                    signed = true;
                }
                if report.unparseable_classes > 0 {
                    warnings.push(format!(
                        "{path}: {} class file(s) could not be parsed (obfuscated or packed)",
                        report.unparseable_classes
                    ));
                }
                tree.set_overlay(id, patched);
                jars.push(report);
            }
            Err(err) => warnings.push(format!("{path}: {err}")),
        }
    }

    let mut unpacked_roots = Vec::new();
    let mut unpacked_classes = 0usize;
    let class_ids: Vec<NodeId> = tree
        .iter()
        .filter(|n| !n.is_dir() && is_loose_class(&tree.relative_path(n)))
        .map(|n| n.id)
        .collect();
    for id in class_ids {
        let Some(node) = tree.get(id).cloned() else {
            continue;
        };
        let rel = display(tree, &node);
        let bytes = match read_capped(&node, read) {
            Ok(b) => b,
            Err(err) => {
                warnings.push(format!("could not read {rel}: {err:#}"));
                continue;
            }
        };
        match classfile::rewrite_register_access(&bytes) {
            Ok(rewritten) if rewritten.skipped_shim => {}
            Ok(rewritten) if rewritten.replaced > 0 => {
                tree.set_overlay(id, rewritten.bytes);
                unpacked_classes += 1;
                if let Some(root) = unpacked_root(&rel) {
                    unpacked_roots.push(root);
                }
            }
            Ok(_) => {}
            Err(ClassError::BadMagic) => {}
            Err(_) => {
                warnings.push(format!(
                    "{rel}: class file could not be parsed (obfuscated or packed)"
                ));
            }
        }
    }
    unpacked_roots.sort();
    unpacked_roots.dedup();
    if unpacked_classes > 0 {
        let shim = classfile::shim_class(opts.region.value(), jar_opts.country);
        for root in unpacked_roots {
            tree.insert_overlay(&format!("{root}/com/z/v.class"), shim.clone());
        }
    }

    let config_ids: Vec<NodeId> = tree
        .iter()
        .filter(|n| {
            !n.is_dir()
                && bdj_jar::is_config_name(&display(tree, n))
                && !is_inside_jar_file(&display(tree, n))
        })
        .map(|n| n.id)
        .collect();
    for id in config_ids {
        let Some(node) = tree.get(id).cloned() else {
            continue;
        };
        let bytes = match read_capped(&node, read) {
            Ok(b) => b,
            Err(_) => continue,
        };
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if let Some(patched) = bdj_jar::patch_config(text, opts.region) {
                tree.set_overlay(id, patched.into_bytes());
                loose_config += 1;
            }
        }
    }

    PatchOut {
        jars,
        unpacked_classes,
        loose_config,
        signed,
        warnings,
    }
}

fn apply_fallback<F>(tree: &mut DiscTree, kind: FallbackKind, read: &mut F) -> FallbackDisc
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let version = index_version(tree, read);
    let playlists = playlists(tree, read);
    let disc = hdmv_fallback::generate(&playlists, &version, kind);
    overlay_generated(tree, &disc);
    detach_bdj(tree);
    disc
}

fn overlay_generated(tree: &mut DiscTree, disc: &FallbackDisc) {
    let targets: Vec<NodeId> = tree
        .iter()
        .filter(|n| !n.is_dir() && is_index_or_movie(&tree.relative_path(n)))
        .map(|n| n.id)
        .collect();
    for id in targets {
        let Some(node) = tree.get(id) else { continue };
        let rel = display(tree, node);
        let upper = rel.to_ascii_uppercase();
        if upper.ends_with("INDEX.BDMV") {
            tree.set_overlay(id, disc.index.clone());
        } else if upper.ends_with("MOVIEOBJECT.BDMV") {
            tree.set_overlay(id, disc.movie_object.clone());
        }
    }
}

fn detach_bdj(tree: &mut DiscTree) {
    let ids: Vec<NodeId> = tree
        .iter()
        .filter(|n| is_bdj_tree(&tree.relative_path(n)))
        .map(|n| n.id)
        .collect();
    for id in ids {
        if tree.get(id).is_some() {
            tree.detach(id);
        }
    }
}

fn playlists<F>(tree: &DiscTree, read: &mut F) -> Vec<PlaylistRef>
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let mut clips: HashMap<String, u64> = HashMap::new();
    for node in tree.iter() {
        if node.is_dir() {
            continue;
        }
        let rel = display(tree, node);
        if !is_under(&rel, &["BDMV", "STREAM"]) {
            continue;
        }
        let Some(name) = rel.rsplit('/').next() else {
            continue;
        };
        let stem = name.split('.').next().unwrap_or(name);
        if stem.len() == 5
            && stem.bytes().all(|b| b.is_ascii_digit())
            && name.to_ascii_lowercase().ends_with(".m2ts")
        {
            clips.insert(stem.to_string(), node.size);
        }
    }
    let mut out = Vec::new();
    for node in tree.iter() {
        if node.is_dir() {
            continue;
        }
        let rel = display(tree, node);
        if !is_under(&rel, &["BDMV", "PLAYLIST"]) {
            continue;
        }
        let Some(name) = rel.rsplit('/').next() else {
            continue;
        };
        let Some(id) = hdmv_fallback::playlist_id(name) else {
            continue;
        };
        let bytes = read_capped(node, read).unwrap_or_default();
        let referenced = hdmv_fallback::referenced_clips(&bytes);
        let clip_bytes = if referenced.is_empty() {
            node.size
        } else {
            referenced
                .iter()
                .map(|c| clips.get(c).copied().unwrap_or(0))
                .sum()
        };
        out.push(PlaylistRef { id, clip_bytes });
    }
    out
}

fn index_version<F>(tree: &DiscTree, read: &mut F) -> [u8; 4]
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let Some(node) = tree
        .iter()
        .find(|n| !n.is_dir() && display(tree, n).eq_ignore_ascii_case("BDMV/index.bdmv"))
    else {
        return *b"0200";
    };
    let Ok(bytes) = read_capped(node, read) else {
        return *b"0200";
    };
    if bytes.len() >= 8 && &bytes[0..4] == b"INDX" {
        let mut v = [0u8; 4];
        v.copy_from_slice(&bytes[4..8]);
        if v == *b"0200" || v == *b"0300" || v == *b"0030" {
            return v;
        }
    }
    *b"0200"
}

fn read_capped<F>(node: &Node, read: &mut F) -> Result<Vec<u8>>
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    const CAP: u64 = 64 * 1024 * 1024;
    if node.size > CAP {
        anyhow::bail!("{} is {} bytes", node.path.display(), node.size);
    }
    read(node, 0, node.size as usize)
}

fn signature_warning(mode: SignatureMode) -> String {
    match mode {
        SignatureMode::Strip => {
            "BD-J JARs on this disc are signed. Signatures were removed so software players such as VLC and libbluray can load the patched classes. A hardware player may reject the disc because the studio signature cannot be recreated. app.discroot.crt was kept.".into()
        }
        SignatureMode::Rebuild => {
            "BD-J JARs on this disc are signed. MANIFEST.MF and SIG-BD00.SF were rebuilt with BDJ-Signature-Version: 1.0 and app.discroot.crt was kept, but the cryptographic signature cannot be recreated without the studio key. A hardware player may reject the disc.".into()
        }
    }
}

fn fallback_warning(kind: FallbackKind, playlist: u16) -> String {
    match kind {
        FallbackKind::Direct => format!(
            "region-free HDMV fallback keeps every .m2ts and .mpls byte unchanged, omits /BDMV/JAR and /AACS, and auto-plays playlist {playlist:05}. Other feature playlists are separate titles."
        ),
        FallbackKind::Menu => {
            "region-free HDMV fallback keeps every .m2ts and .mpls byte unchanged, omits /BDMV/JAR and /AACS, and exposes each playlist as an HDMV title. Top Menu jumps to title 1. This is a title list, not a drawn button menu.".into()
        }
    }
}

fn display(tree: &DiscTree, node: &Node) -> String {
    tree.relative_path(node)
        .to_string_lossy()
        .replace('\\', "/")
}

fn components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_uppercase()),
            _ => None,
        })
        .collect()
}

fn is_bdj_tree(path: &Path) -> bool {
    let c = components(path);
    matches!(
        c.as_slice(),
        [b, d] if b == "BDMV" && (d == "JAR" || d == "BDJO"),
    ) || matches!(
        c.as_slice(),
        [b, bak, d] if b == "BDMV" && bak == "BACKUP" && (d == "JAR" || d == "BDJO"),
    )
}

fn is_jar_path(path: &Path) -> bool {
    let rel = path.to_string_lossy().replace('\\', "/");
    let upper = rel.to_ascii_uppercase();
    upper.ends_with(".JAR") && (upper.contains("BDMV/JAR/") || upper.contains("BDMV/BACKUP/JAR/"))
}

fn is_loose_class(path: &Path) -> bool {
    let rel = path.to_string_lossy().replace('\\', "/");
    let upper = rel.to_ascii_uppercase();
    upper.ends_with(".CLASS") && (upper.contains("BDMV/JAR/") || upper.contains("BDMV/BACKUP/JAR/"))
}

fn is_inside_jar_file(rel: &str) -> bool {
    rel.to_ascii_lowercase().contains(".jar/")
}

fn unpacked_root(rel: &str) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    let jar_at = parts.iter().position(|p| p.eq_ignore_ascii_case("JAR"))?;
    let name = parts.last()?;
    if !name.to_ascii_lowercase().ends_with(".class") {
        return None;
    }
    if parts.len() == jar_at + 2 {
        Some(parts[..=jar_at].join("/"))
    } else if parts.len() > jar_at + 2 {
        Some(parts[..=jar_at + 1].join("/"))
    } else {
        None
    }
}

fn is_under(rel: &str, prefix: &[&str]) -> bool {
    let parts: Vec<String> = rel
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| p.to_ascii_uppercase())
        .collect();
    if parts.len() < prefix.len() + 1 {
        return false;
    }
    // Ignore BACKUP copies: BDMV/BACKUP/PLAYLIST should not drive the feature pick.
    if parts.len() > 2 && parts[0] == "BDMV" && parts[1] == "BACKUP" {
        return false;
    }
    parts.iter().zip(prefix).all(|(a, b)| a == *b)
}

fn is_index_or_movie(path: &Path) -> bool {
    let rel = path.to_string_lossy().replace('\\', "/");
    let upper = rel.to_ascii_uppercase();
    upper.ends_with("INDEX.BDMV") || upper.ends_with("MOVIEOBJECT.BDMV")
}

fn tree_has_bdj_dir(tree: &DiscTree) -> bool {
    tree.iter().any(|n| is_bdj_tree(&tree.relative_path(n)))
}

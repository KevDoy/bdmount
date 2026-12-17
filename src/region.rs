//! Apply HDMV region/country patches to a [`DiscTree`] and detect BD-J.

use std::path::{Component, Path};

use anyhow::Result;
use tracing::warn;

use crate::disc::{DiscTree, Node, NodeId};
use crate::movie_object::{self, Patch, Region};

/// What to write in place of PSR 20 and PSR 19.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionPatch {
    pub region: Region,
    pub country: String,
}

impl RegionPatch {
    /// `None` when the user did not ask to strip checks.
    ///
    /// `--region` or `--country` alone implies stripping. The defaults are
    /// region A and country `US`.
    pub fn from_flags(
        strip: bool,
        region: Option<Region>,
        country: Option<String>,
    ) -> Option<Self> {
        if !strip && region.is_none() && country.is_none() {
            return None;
        }
        Some(Self {
            region: region.unwrap_or(Region::A),
            country: country.unwrap_or_else(|| "US".into()),
        })
    }

    fn to_patch(&self) -> Result<Patch, String> {
        let bytes = self.country.as_bytes();
        if bytes.len() != 2 || !bytes.iter().all(|b| b.is_ascii_uppercase()) {
            return Err(format!(
                "country {:?} is not an uppercase ISO 3166-1 alpha-2 code",
                self.country
            ));
        }
        Ok(Patch {
            region: self.region,
            country: [bytes[0], bytes[1]],
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BdjScan {
    pub jar_present: bool,
    /// BD-J objects in FirstPlayback, TopMenu, and titles. `None` when
    /// `index.bdmv` could not be read or parsed.
    pub bdj_objects: Option<u32>,
    pub index_error: Option<String>,
}

impl BdjScan {
    pub fn has_bdj(&self) -> bool {
        self.jar_present || self.bdj_objects.unwrap_or(0) > 0
    }

    pub fn warning(&self) -> Option<String> {
        if self.has_bdj() {
            let mut why = Vec::new();
            if self.jar_present {
                why.push("/BDMV/JAR".to_string());
            }
            if let Some(n) = self.bdj_objects.filter(|n| *n > 0) {
                let noun = if n == 1 {
                    "BD-J title object"
                } else {
                    "BD-J title objects"
                };
                why.push(format!("{n} {noun} in index.bdmv"));
            }
            return Some(format!(
                "this disc has BD-J ({}). Java-based (BD-J) region checks are not patched yet",
                why.join(", ")
            ));
        }
        self.index_error.as_ref().map(|err| {
            format!(
                "could not scan BDMV/index.bdmv for BD-J titles ({err}). Java-based (BD-J) region checks are not patched yet"
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchReport {
    pub path: String,
    pub commands: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionReport {
    pub bdj: BdjScan,
    pub patches: Vec<PatchReport>,
}

/// Read `index.bdmv`, warn about BD-J, and optionally patch every
/// `MovieObject.bdmv` (including `BDMV/BACKUP`).
pub fn prepare<F>(tree: &mut DiscTree, patch: Option<&RegionPatch>, mut read: F) -> RegionReport
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let bdj = inspect_bdj(tree, &mut read);
    let patches = if let Some(patch) = patch {
        apply_patches(tree, patch, &mut read)
    } else {
        Vec::new()
    };
    RegionReport { bdj, patches }
}

pub fn print_report_opts(report: &RegionReport, warn_unpatched_bdj: bool) {
    if warn_unpatched_bdj {
        if let Some(msg) = report.bdj.warning() {
            warn!("{msg}");
            eprintln!("warning: {msg}");
        }
    }
    for patch in &report.patches {
        match &patch.error {
            Some(err) => {
                let msg = format!("left {} unchanged: {err}", patch.path);
                warn!("{msg}");
                eprintln!("warning: {msg}");
            }
            None if patch.commands > 0 => {
                println!(
                    "patched {}: {} HDMV region/country check(s) rewritten",
                    patch.path, patch.commands
                );
            }
            None => {
                println!("{}: no PSR 19 or PSR 20 reads", patch.path);
            }
        }
    }
}

fn inspect_bdj<F>(tree: &DiscTree, read: &mut F) -> BdjScan
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let jar_present = tree
        .iter()
        .any(|node| node.is_dir() && rel_is(tree, node, &["BDMV", "JAR"]));
    let Some(index) = tree
        .iter()
        .find(|node| !node.is_dir() && rel_is(tree, node, &["BDMV", "INDEX.BDMV"]))
    else {
        return BdjScan {
            jar_present,
            bdj_objects: None,
            index_error: Some("BDMV/index.bdmv is not in the tree".into()),
        };
    };
    match read_capped(index, read) {
        Ok(bytes) => match count_bdj_objects(&bytes) {
            Ok(n) => BdjScan {
                jar_present,
                bdj_objects: Some(n),
                index_error: None,
            },
            Err(err) => BdjScan {
                jar_present,
                bdj_objects: None,
                index_error: Some(err.into()),
            },
        },
        Err(err) => BdjScan {
            jar_present,
            bdj_objects: None,
            index_error: Some(format!("{err:#}")),
        },
    }
}

fn apply_patches<F>(tree: &mut DiscTree, patch: &RegionPatch, read: &mut F) -> Vec<PatchReport>
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let movie_patch = match patch.to_patch() {
        Ok(p) => p,
        Err(err) => {
            return vec![PatchReport {
                path: "MovieObject.bdmv".into(),
                commands: 0,
                error: Some(err),
            }];
        }
    };
    let ids: Vec<NodeId> = tree
        .iter()
        .filter(|node| !node.is_dir() && is_movie_object(tree, node))
        .map(|node| node.id)
        .collect();
    if ids.is_empty() {
        return vec![PatchReport {
            path: "BDMV/MovieObject.bdmv".into(),
            commands: 0,
            error: Some("file not found on the disc".into()),
        }];
    }
    let mut reports = Vec::new();
    for id in ids {
        let Some(node) = tree.get(id).cloned() else {
            continue;
        };
        let path = display_rel(tree, &node);
        let bytes = match read_capped(&node, read) {
            Ok(bytes) => bytes,
            Err(err) => {
                reports.push(PatchReport {
                    path,
                    commands: 0,
                    error: Some(format!("{err:#}")),
                });
                continue;
            }
        };
        match movie_object::patch_bytes(&bytes, movie_patch) {
            Ok(patched) => {
                if patched.bytes != bytes {
                    tree.set_overlay(id, patched.bytes);
                }
                reports.push(PatchReport {
                    path,
                    commands: patched.commands,
                    error: None,
                });
            }
            Err(err) => {
                reports.push(PatchReport {
                    path,
                    commands: 0,
                    error: Some(format!(
                        "{err}; refusing to patch a MovieObject.bdmv that does not round-trip"
                    )),
                });
            }
        }
    }
    reports
}

fn read_capped<F>(node: &Node, read: &mut F) -> Result<Vec<u8>>
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    const CAP: u64 = 16 * 1024 * 1024;
    if node.size > CAP {
        anyhow::bail!(
            "{} is {} bytes; refusing to buffer it",
            node.path.display(),
            node.size
        );
    }
    read(node, 0, node.size as usize)
}

fn is_movie_object(tree: &DiscTree, node: &Node) -> bool {
    let rel = tree.relative_path(node);
    let name_ok = rel
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("MovieObject.bdmv"));
    let under_bdmv = rel
        .components()
        .any(|c| matches!(c, Component::Normal(s) if s.eq_ignore_ascii_case("BDMV")));
    name_ok && under_bdmv
}

fn rel_is(tree: &DiscTree, node: &Node, parts: &[&str]) -> bool {
    let comps = normal_components(&tree.relative_path(node));
    comps.len() == parts.len() && comps.iter().zip(parts).all(|(a, b)| a == *b)
}

fn display_rel(tree: &DiscTree, node: &Node) -> String {
    tree.relative_path(node)
        .to_string_lossy()
        .replace('\\', "/")
}

fn normal_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_uppercase()),
            _ => None,
        })
        .collect()
}

/// Count BD-J objects in `index.bdmv` (FirstPlayback, TopMenu, and titles).
///
/// Object type is the top two bits of each 12-byte index object: `1` is HDMV
/// and `2` is BD-J. `Indexes_start_address` is the u32 at offset 8.
pub fn count_bdj_objects(data: &[u8]) -> Result<u32, &'static str> {
    if data.len() < 40 || &data[0..4] != b"INDX" {
        return Err("not an index.bdmv");
    }
    let start = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
    if start < 40 || start.saturating_add(4) > data.len() {
        return Err("indexes start out of range");
    }
    let indexes = &data[start..];
    let length = u32::from_be_bytes(indexes[0..4].try_into().unwrap()) as usize;
    let body_end = 4usize.saturating_add(length);
    if body_end > indexes.len() {
        return Err("indexes length exceeds file");
    }
    let body = &indexes[4..body_end];
    if body.len() < 12 + 12 + 2 {
        return Err("indexes truncated");
    }
    let mut count = 0u32;
    if object_is_bdj(&body[0..12]) {
        count += 1;
    }
    if object_is_bdj(&body[12..24]) {
        count += 1;
    }
    let ntitles = u16::from_be_bytes(body[24..26].try_into().unwrap()) as usize;
    let titles = &body[26..];
    if titles.len() < ntitles.saturating_mul(12) {
        return Err("title list truncated");
    }
    let (titles, _) = titles.as_chunks::<12>();
    for title in titles.iter().take(ntitles) {
        if object_is_bdj(title) {
            count += 1;
        }
    }
    Ok(count)
}

fn object_is_bdj(object: &[u8]) -> bool {
    object.first().is_some_and(|b| b >> 6 == 2)
}

#[cfg(test)]
pub(crate) fn index_with_object_types(first: u8, top: u8, titles: &[u8]) -> Vec<u8> {
    let mut indexes = Vec::new();
    let length = (12 + 12 + 2 + 12 * titles.len()) as u32;
    indexes.extend_from_slice(&length.to_be_bytes());
    fn push_obj(indexes: &mut Vec<u8>, ty: u8) {
        let mut object = [0u8; 12];
        object[0] = ty;
        indexes.extend_from_slice(&object);
    }
    push_obj(&mut indexes, first);
    push_obj(&mut indexes, top);
    indexes.extend_from_slice(&(titles.len() as u16).to_be_bytes());
    for ty in titles {
        push_obj(&mut indexes, *ty);
    }
    let start = 40u32;
    let mut file = vec![0u8; 40];
    file[0..4].copy_from_slice(b"INDX");
    file[4..8].copy_from_slice(b"0200");
    file[8..12].copy_from_slice(&start.to_be_bytes());
    file.extend_from_slice(&indexes);
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDMV: u8 = 0x40;
    const BDJ: u8 = 0x80;

    #[test]
    fn counts_bdj_objects_and_rejects_garbage() {
        let mixed = index_with_object_types(BDJ, HDMV, &[BDJ, HDMV]);
        assert_eq!(count_bdj_objects(&mixed).unwrap(), 2);
        let hdmv = index_with_object_types(HDMV, HDMV, &[HDMV]);
        assert_eq!(count_bdj_objects(&hdmv).unwrap(), 0);
        assert!(count_bdj_objects(b"INDX0200").is_err());
        assert!(count_bdj_objects(b"nope").is_err());
    }

    #[test]
    fn warning_names_jar_and_titles() {
        let both = BdjScan {
            jar_present: true,
            bdj_objects: Some(2),
            index_error: None,
        };
        let msg = both.warning().unwrap();
        assert!(msg.contains("/BDMV/JAR"));
        assert!(msg.contains("2 BD-J title objects"));
        assert!(msg.contains("Java-based (BD-J) region checks are not patched yet"));
        let jar_only = BdjScan {
            jar_present: true,
            bdj_objects: Some(0),
            index_error: None,
        };
        assert!(jar_only.warning().unwrap().contains("/BDMV/JAR"));
        let clean = BdjScan {
            jar_present: false,
            bdj_objects: Some(0),
            index_error: None,
        };
        assert!(clean.warning().is_none());
    }

    #[test]
    fn flags_default_to_region_a_and_us() {
        assert!(RegionPatch::from_flags(false, None, None).is_none());
        let patch = RegionPatch::from_flags(true, None, None).unwrap();
        assert_eq!(patch.region, Region::A);
        assert_eq!(patch.country, "US");
        let implied = RegionPatch::from_flags(false, Some(Region::B), Some("JP".into())).unwrap();
        assert_eq!(implied.region, Region::B);
        assert_eq!(implied.country, "JP");
    }
}

//! Copy a Blu-ray folder (or a raw device) out as a decrypted tree.
//!
//! `AACS/` is omitted unless the caller asks for it. HDMV region and country
//! checks are removed when a [`RegionPatch`] is set. Encrypted streams are
//! read through libmmbd; a folder with no encrypted streams is copied
//! directly so a backup does not need MakeMKV.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};

use crate::decrypt::{self, DecryptEngine};
use crate::disc::{self, DiscTree, Node, NodeKind, TreeOptions};
use crate::rawudf::RawUdf;
use crate::region::{self, RegionPatch, RegionReport};

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub skip_aacs: bool,
    pub region: Option<RegionPatch>,
}

pub struct BackupReport {
    pub files: usize,
    pub region: RegionReport,
}

pub fn run(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    prepare_dest(source, dest)?;
    if source.starts_with("/dev/") {
        run_device(source, dest, opts)
    } else {
        run_folder(source, dest, opts)
    }
}

fn run_folder(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    let mut tree = DiscTree::scan_with(
        source,
        &TreeOptions {
            skip_aacs: opts.skip_aacs,
        },
    )?;
    if tree.encrypted_count > 0 {
        let mmbd = crate::mount::open_disc(source)?;
        let engine = DecryptEngine::new(mmbd, 8 * 1024 * 1024);
        let region = region::prepare(&mut tree, opts.region.as_ref(), |node, offset, count| {
            engine.read(node, offset, count)
        });
        let files = copy_tree(&tree, dest, |node, offset, count| {
            engine.read(node, offset, count)
        })?;
        engine.shutdown();
        return Ok(BackupReport { files, region });
    }
    let region = region::prepare(&mut tree, opts.region.as_ref(), read_node);
    let files = copy_tree(&tree, dest, read_node)?;
    Ok(BackupReport { files, region })
}

fn run_device(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    let udf = Arc::new(Mutex::new(RawUdf::open(source)?));
    let mut tree = DiscTree::scan_udf_with(
        &udf,
        &TreeOptions {
            skip_aacs: opts.skip_aacs,
        },
    )?;
    let mmbd = crate::mount::open_disc(source)?;
    let engine = DecryptEngine::new_with_udf(mmbd, 8 * 1024 * 1024, udf);
    let region = region::prepare(&mut tree, opts.region.as_ref(), |node, offset, count| {
        engine.read(node, offset, count)
    });
    let files = copy_tree(&tree, dest, |node, offset, count| {
        engine.read(node, offset, count)
    })?;
    engine.shutdown();
    Ok(BackupReport { files, region })
}

fn prepare_dest(source: &Path, dest: &Path) -> Result<()> {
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
        fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    }
    Ok(())
}

fn copy_tree(
    tree: &DiscTree,
    dest: &Path,
    mut read: impl FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
) -> Result<usize> {
    copy_children(tree, disc::ROOT_ID, dest, &mut read)
}

fn copy_children(
    tree: &DiscTree,
    parent: disc::NodeId,
    dest_root: &Path,
    read: &mut impl FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
) -> Result<usize> {
    let mut files = 0usize;
    for &cid in tree.children(parent) {
        let Some(node) = tree.get(cid) else { continue };
        let target = dest_root.join(tree.relative_path(node));
        if node.is_dir() {
            fs::create_dir_all(&target)
                .with_context(|| format!("creating {}", target.display()))?;
            files += copy_children(tree, cid, dest_root, read)?;
        } else {
            if let Some(parent_dir) = target.parent() {
                fs::create_dir_all(parent_dir)?;
            }
            write_file(node, &target, read)?;
            files += 1;
        }
    }
    Ok(files)
}

fn write_file(
    node: &Node,
    dest: &Path,
    read: &mut impl FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
) -> Result<()> {
    let mut out = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut offset = 0u64;
    while offset < node.size {
        let count = ((node.size - offset) as usize).min(1024 * 1024);
        let buf =
            read(node, offset, count).with_context(|| format!("read {}", node.path.display()))?;
        if buf.is_empty() {
            break;
        }
        out.write_all(&buf)?;
        offset += buf.len() as u64;
    }
    Ok(())
}

fn read_node(node: &Node, offset: u64, count: usize) -> Result<Vec<u8>> {
    match &node.kind {
        NodeKind::Overlay { data } => Ok(slice_bytes(data, offset, count)),
        NodeKind::Passthrough => decrypt::read_plain(&node.path, offset, count),
        NodeKind::Encrypted { .. } => {
            bail!(
                "encrypted stream {} needs MakeMKV's libmmbd",
                node.path.display()
            )
        }
        NodeKind::Dir { .. } => bail!("{} is a directory", node.path.display()),
    }
}

fn slice_bytes(data: &[u8], offset: u64, count: usize) -> Vec<u8> {
    let len = data.len() as u64;
    if offset >= len || count == 0 {
        return Vec::new();
    }
    let start = offset as usize;
    let end = start.saturating_add(count).min(data.len());
    data[start..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movie_object::{self, Region};
    use crate::region::index_with_object_types;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(kind: &str) -> std::path::PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bdmount-backup-{kind}-{n}"))
    }

    fn write_disc(root: &Path, movie: &[u8], index: &[u8]) {
        fs::create_dir_all(root.join("BDMV/JAR")).unwrap();
        fs::create_dir_all(root.join("BDMV/BACKUP")).unwrap();
        fs::create_dir_all(root.join("BDMV/CLIPINF")).unwrap();
        fs::create_dir_all(root.join("AACS")).unwrap();
        fs::write(root.join("BDMV/index.bdmv"), index).unwrap();
        fs::write(root.join("BDMV/MovieObject.bdmv"), movie).unwrap();
        fs::write(root.join("BDMV/BACKUP/MovieObject.bdmv"), movie).unwrap();
        fs::write(root.join("BDMV/CLIPINF/00000.clpi"), b"clip").unwrap();
        fs::write(root.join("BDMV/JAR/00000.jar"), b"jar").unwrap();
        fs::write(root.join("AACS/MKB_RO.inf"), b"secret").unwrap();
    }

    #[test]
    fn backup_skips_aacs_patches_movie_objects_and_reports_bdj() {
        let root = scratch("src");
        let dest = scratch("dst");
        let movie = movie_object::assemble_movie_object(
            b"0200",
            &[vec![
                movie_object::move_from_psr(20, 0),
                movie_object::compare_eq_psr(19, 1),
            ]],
            2,
            b"EXT!",
        );
        let index = index_with_object_types(0x80, 0x40, &[0x80]);
        write_disc(&root, &movie, &index);

        let report = run(
            &root,
            &dest,
            &BackupOptions {
                skip_aacs: true,
                region: Some(RegionPatch {
                    region: Region::A,
                    country: "US".into(),
                }),
            },
        )
        .unwrap();

        assert!(!dest.join("AACS").exists());
        assert_eq!(
            fs::read(dest.join("BDMV/CLIPINF/00000.clpi")).unwrap(),
            b"clip"
        );
        assert_eq!(fs::read(dest.join("BDMV/JAR/00000.jar")).unwrap(), b"jar");
        let expected = movie_object::patch_bytes(
            &movie,
            movie_object::Patch {
                region: Region::A,
                country: *b"US",
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(dest.join("BDMV/MovieObject.bdmv")).unwrap(),
            expected.bytes
        );
        assert_eq!(
            fs::read(dest.join("BDMV/BACKUP/MovieObject.bdmv")).unwrap(),
            expected.bytes
        );
        assert!(report.region.bdj.has_bdj());
        let warning = report.region.bdj.warning().unwrap();
        assert!(warning.contains("/BDMV/JAR"));
        assert!(warning.contains("Java-based (BD-J) region checks are not patched yet"));
        assert_eq!(report.region.bdj.bdj_objects, Some(2));
        assert!(
            report
                .region
                .patches
                .iter()
                .all(|p| p.error.is_none() && p.commands == 2)
        );
        assert_eq!(report.files, 5);

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn backup_can_keep_aacs() {
        let root = scratch("src-aacs");
        let dest = scratch("dst-aacs");
        let movie = movie_object::assemble_movie_object(b"0030", &[vec![[0u8; 12]]], 0, b"");
        write_disc(&root, &movie, &index_with_object_types(0x40, 0x40, &[]));
        run(
            &root,
            &dest,
            &BackupOptions {
                skip_aacs: false,
                region: None,
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("AACS/MKB_RO.inf")).unwrap(), b"secret");
        assert_eq!(fs::read(dest.join("BDMV/MovieObject.bdmv")).unwrap(), movie);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }
}

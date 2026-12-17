//! Copy a Blu-ray folder (or a raw device) out as a decrypted tree.
//!
//! `AACS/` is always omitted. HDMV region and country checks are removed when
//! a [`RegionPatch`] is set. BD-J JARs are patched, or replaced by a region-free
//! HDMV fallback, when [`RegionFreeOptions`] asks for that. Encrypted streams are
//! read through libmmbd; a folder with no encrypted streams is copied
//! directly so a backup does not need MakeMKV.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};

use crate::decrypt::{self, DecryptEngine};
use crate::disc::{self, DiscTree, Node, NodeKind, TreeOptions};
use crate::dvd_backup::{self, DvdReport};
use crate::rawudf::RawUdf;
use crate::region::{self, BdjScan, RegionPatch, RegionReport};
use crate::region_free::{self, LadderAction, LadderReport, RegionFreeOptions};

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub region: Option<RegionPatch>,
    pub region_free: RegionFreeOptions,
    /// Write a UDF / hybrid ISO. Also implied when `dest` ends in `.iso`.
    pub iso: bool,
    /// DVD only: CSS decrypt + region mask + RCE. Off keeps a byte-for-byte copy.
    pub dvd_region_free: bool,
    /// DVD player region 1-8 substituted for `SPRM(20)`. Implies [`Self::dvd_region_free`].
    pub dvd_region: Option<u8>,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            region: None,
            region_free: RegionFreeOptions {
                region: crate::movie_object::Region::A,
                country: None,
                bdj: crate::region_free::BdjMode::Off,
                signatures: crate::bdj_jar::SignatureMode::Strip,
                fallback: crate::region_free::FallbackMode::Off,
            },
            iso: false,
            dvd_region_free: false,
            dvd_region: None,
        }
    }
}

#[derive(Debug)]
pub struct BackupReport {
    pub files: usize,
    pub region: RegionReport,
    pub ladder: LadderReport,
    pub dvd: Option<DvdReport>,
    pub iso: bool,
}

pub fn run(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    let iso = opts.iso || dest_is_iso(dest);
    match crate::media::detect(source)? {
        crate::media::DiscKind::Dvd => {
            if opts.region.is_some() || opts.region_free.enabled() {
                eprintln!(
                    "warning: HDMV --strip-region / --bdj / --hdmv-fallback apply to Blu-ray. DVD region removal is --region-free."
                );
            }
            let outcome = dvd_backup::run(
                source,
                dest,
                &dvd_backup::DvdOpts {
                    region_free: opts.dvd_region_free || opts.dvd_region.is_some(),
                    target_region: opts.dvd_region,
                },
                iso,
            )?;
            let (region, ladder) = quiet_bd();
            Ok(BackupReport {
                files: outcome.files,
                region,
                ladder,
                dvd: Some(outcome.report),
                iso,
            })
        }
        crate::media::DiscKind::BluRay => run_bluray(source, dest, opts, iso),
    }
}

fn dest_is_iso(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
}

fn quiet_bd() -> (RegionReport, LadderReport) {
    (
        RegionReport {
            bdj: BdjScan {
                jar_present: false,
                bdj_objects: Some(0),
                index_error: None,
            },
            patches: Vec::new(),
        },
        LadderReport {
            action: LadderAction::None,
            jars: Vec::new(),
            unpacked_classes: 0,
            warnings: Vec::new(),
            main_playlist: None,
        },
    )
}

fn run_bluray(source: &Path, dest: &Path, opts: &BackupOptions, iso: bool) -> Result<BackupReport> {
    if opts.dvd_region_free || opts.dvd_region.is_some() {
        eprintln!(
            "warning: --region-free applies to DVD. This disc is a Blu-ray; HDMV flags are --strip-region, --bdj, and --hdmv-fallback."
        );
    }
    if !iso {
        prepare_dest(source, dest)?;
        return if source.starts_with("/dev/") {
            run_device(source, dest, opts)
        } else {
            run_folder(source, dest, opts)
        };
    }
    prepare_iso_dest(source, dest)?;
    let staging = temp_dir("bd-iso")?;
    let staged = staging.clone();
    let result = (|| {
        let mut report = if source.starts_with("/dev/") {
            run_device(source, &staged, opts)?
        } else {
            run_folder(source, &staged, opts)?
        };
        crate::isoimg::write_udf250(&staged, dest)?;
        report.iso = true;
        Ok(report)
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

fn prepare_iso_dest(source: &Path, dest: &Path) -> Result<()> {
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
        bail!("destination {} already exists", dest.display());
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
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

fn run_folder(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    let mut tree = DiscTree::scan_with(source, &TreeOptions { skip_aacs: true })?;
    if tree.encrypted_count > 0 {
        let mmbd = crate::mount::open_disc(source)?;
        let engine = DecryptEngine::new(mmbd, 8 * 1024 * 1024);
        let (region, ladder) = finish(&mut tree, opts, |node, offset, count| {
            engine.read(node, offset, count)
        });
        let files = copy_tree(&tree, dest, |node, offset, count| {
            engine.read(node, offset, count)
        })?;
        engine.shutdown();
        return Ok(BackupReport {
            files,
            region,
            ladder,
            dvd: None,
            iso: false,
        });
    }
    let (region, ladder) = finish(&mut tree, opts, read_node);
    let files = copy_tree(&tree, dest, read_node)?;
    Ok(BackupReport {
        files,
        region,
        ladder,
        dvd: None,
        iso: false,
    })
}

fn finish<F>(tree: &mut DiscTree, opts: &BackupOptions, mut read: F) -> (RegionReport, LadderReport)
where
    F: FnMut(&Node, u64, usize) -> Result<Vec<u8>>,
{
    let region = region::prepare(tree, opts.region.as_ref(), &mut read);
    let ladder = region_free::apply(tree, &opts.region_free, &mut read);
    (region, ladder)
}

fn run_device(source: &Path, dest: &Path, opts: &BackupOptions) -> Result<BackupReport> {
    let udf = Arc::new(Mutex::new(RawUdf::open(source)?));
    let mut tree = DiscTree::scan_udf_with(&udf, &TreeOptions { skip_aacs: true })?;
    let mmbd = crate::mount::open_disc(source)?;
    let engine = DecryptEngine::new_with_udf(mmbd, 8 * 1024 * 1024, udf);
    let (region, ladder) = finish(&mut tree, opts, |node, offset, count| {
        engine.read(node, offset, count)
    });
    let files = copy_tree(&tree, dest, |node, offset, count| {
        engine.read(node, offset, count)
    })?;
    engine.shutdown();
    Ok(BackupReport {
        files,
        region,
        ladder,
        dvd: None,
        iso: false,
    })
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

    fn region_free_off() -> crate::region_free::RegionFreeOptions {
        crate::region_free::RegionFreeOptions {
            region: Region::A,
            country: None,
            bdj: crate::region_free::BdjMode::Off,
            signatures: crate::bdj_jar::SignatureMode::Strip,
            fallback: crate::region_free::FallbackMode::Off,
        }
    }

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
                region: Some(RegionPatch {
                    region: Region::A,
                    country: "US".into(),
                }),
                region_free: region_free_off(),
                ..BackupOptions::default()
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
    fn backup_always_omits_aacs() {
        let root = scratch("src-aacs");
        let dest = scratch("dst-aacs");
        let movie = movie_object::assemble_movie_object(b"0030", &[vec![[0u8; 12]]], 0, b"");
        write_disc(&root, &movie, &index_with_object_types(0x40, 0x40, &[]));
        run(
            &root,
            &dest,
            &BackupOptions {
                region: None,
                region_free: region_free_off(),
                ..BackupOptions::default()
            },
        )
        .unwrap();
        assert!(!dest.join("AACS").exists());
        assert_eq!(fs::read(dest.join("BDMV/MovieObject.bdmv")).unwrap(), movie);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn bdj_patch_keeps_streams_and_fallback_drops_jars() {
        use crate::classfile;
        use crate::region_free::{BdjMode, FallbackMode, RegionFreeOptions};
        use std::io::{Cursor, Write};
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;

        let class = classfile::class_with_utf8(&[b"org/bluray/system/RegisterAccess"]);
        let mut jar = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        jar.start_file("com/studio/Main.class", opts).unwrap();
        jar.write_all(&class).unwrap();
        jar.start_file("META-INF/SIG-BD00.RSA", opts).unwrap();
        jar.write_all(b"sig").unwrap();
        let jar = jar.finish().unwrap().into_inner();

        let root = scratch("ladder");
        fs::create_dir_all(root.join("BDMV/PLAYLIST")).unwrap();
        fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        fs::create_dir_all(root.join("BDMV/JAR")).unwrap();
        fs::create_dir_all(root.join("AACS")).unwrap();
        fs::write(root.join("BDMV/index.bdmv"), b"INDX0200").unwrap();
        fs::write(root.join("BDMV/MovieObject.bdmv"), b"MOBJ0200").unwrap();
        // Playlist size stands in for clip size here so the test does not need libmmbd.
        fs::write(root.join("BDMV/PLAYLIST/00010.mpls"), vec![b'P'; 1000]).unwrap();
        fs::write(root.join("BDMV/PLAYLIST/00011.mpls"), vec![b'Q'; 40]).unwrap();
        fs::write(root.join("BDMV/JAR/00000.jar"), &jar).unwrap();
        fs::write(root.join("AACS/MKB_RO.inf"), b"secret").unwrap();

        let patched_dest = scratch("ladder-patch");
        let patched = run(
            &root,
            &patched_dest,
            &BackupOptions {
                region: Some(RegionPatch {
                    region: Region::A,
                    country: "US".into(),
                }),
                region_free: RegionFreeOptions {
                    region: Region::A,
                    country: Some("US".into()),
                    bdj: BdjMode::Patch,
                    signatures: crate::bdj_jar::SignatureMode::Strip,
                    fallback: FallbackMode::Off,
                },
                ..BackupOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            patched.ladder.action,
            crate::region_free::LadderAction::BdjPatch
        ));
        assert_eq!(
            fs::read(patched_dest.join("BDMV/PLAYLIST/00010.mpls")).unwrap(),
            vec![b'P'; 1000]
        );
        assert!(!patched_dest.join("AACS").exists());
        let out_jar = fs::read(patched_dest.join("BDMV/JAR/00000.jar")).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(out_jar)).unwrap();
        let mut saw_shim = false;
        for i in 0..archive.len() {
            let name = archive.by_index(i).unwrap().name().to_string();
            if name.ends_with("com/z/v.class") {
                saw_shim = true;
            }
            assert!(!name.to_ascii_uppercase().contains("SIG-BD"));
        }
        assert!(saw_shim);
        assert!(
            !patched.ladder.warnings.is_empty(),
            "signed JARs warn about hardware players"
        );

        let fb_dest = scratch("ladder-fb");
        let fb = run(
            &root,
            &fb_dest,
            &BackupOptions {
                region: None,
                region_free: RegionFreeOptions {
                    region: Region::B,
                    country: None,
                    bdj: BdjMode::Off,
                    signatures: crate::bdj_jar::SignatureMode::Strip,
                    fallback: FallbackMode::Direct,
                },
                ..BackupOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            fb.ladder.action,
            crate::region_free::LadderAction::HdmvDirect
        ));
        assert_eq!(fb.ladder.main_playlist, Some(10));
        assert!(!fb_dest.join("BDMV/JAR").exists());
        assert!(!fb_dest.join("AACS").exists());
        assert_eq!(
            fs::read(fb_dest.join("BDMV/PLAYLIST/00010.mpls")).unwrap(),
            vec![b'P'; 1000]
        );
        assert_eq!(
            fs::read(fb_dest.join("BDMV/PLAYLIST/00011.mpls")).unwrap(),
            vec![b'Q'; 40]
        );
        let index = fs::read(fb_dest.join("BDMV/index.bdmv")).unwrap();
        assert_eq!(crate::region::count_bdj_objects(&index).unwrap(), 0);
        let movie = crate::movie_object::MovieObjectFile::parse(
            &fs::read(fb_dest.join("BDMV/MovieObject.bdmv")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            movie.serialize(),
            fs::read(fb_dest.join("BDMV/MovieObject.bdmv")).unwrap()
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&patched_dest);
        let _ = fs::remove_dir_all(&fb_dest);
    }

    #[test]
    fn backup_to_iso_is_a_udf250_image() {
        let root = scratch("iso-src");
        let dest = scratch("iso-out").with_extension("iso");
        fs::create_dir_all(root.join("BDMV/CLIPINF")).unwrap();
        fs::write(root.join("BDMV/index.bdmv"), b"INDX0200").unwrap();
        fs::write(root.join("BDMV/CLIPINF/00000.clpi"), vec![0x11; 3000]).unwrap();
        let report = run(
            &root,
            &dest,
            &BackupOptions {
                iso: true,
                ..BackupOptions::default()
            },
        )
        .unwrap();
        assert!(report.iso);
        assert!(report.dvd.is_none());
        let mut udf = crate::rawudf::RawUdf::open(&dest).unwrap();
        assert!(udf.has_bdmv());
        assert_eq!(udf.read_at("BDMV/index.bdmv", 0, 8).unwrap(), b"INDX0200");
        assert_eq!(udf.file_size("BDMV/CLIPINF/00000.clpi").unwrap(), 3000);
        assert_eq!(
            udf.read_at("BDMV/CLIPINF/00000.clpi", 0, 4).unwrap(),
            vec![0x11; 4]
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&dest);
    }
}

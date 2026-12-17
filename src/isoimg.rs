//! Full-disc images for `backup`.
//!
//! Blu-ray trees become a UDF 2.50 image (NSR03, domain revision `0x0250`,
//! metadata partition) so the result is a `BDMV/` disc. DVD trees are handed
//! to macOS `hdiutil makehybrid -iso -joliet -udf -udf-version 1.02`, which
//! writes a hybrid ISO 9660 + Joliet + UDF 1.02 image. Other systems get a
//! clean error instead of a half-written DVD image.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const SECTOR: u64 = 2048;
/// First sector of the physical partition. Volume descriptors and both
/// anchor points sit in front of it.
const PARTITION_START: u64 = 272;
const MAIN_VDS: u64 = 32;
const LVID_SECTOR: u64 = 48;
const RESERVE_VDS: u64 = 80;
const AVDP_SECTOR: u64 = 256;
/// Metadata file body starts on this partition-relative block (allocation
/// unit 16). Blocks 0 and 1 hold the metadata file entries.
const META_BODY: u32 = 16;
const ALLOC_UNIT: u32 = 16;

struct Node {
    name: String,
    src: PathBuf,
    size: u64,
    dir: bool,
    children: Vec<usize>,
    fe_block: u32,
    fid_block: u32,
    fid_blocks: u32,
    fid_bytes: Vec<u8>,
    data_block: u32,
    data_blocks: u32,
}

/// Write `root` (the disc root that contains `BDMV/`) as a UDF 2.50 image.
pub fn write_udf250(root: &Path, dest: &Path) -> Result<()> {
    let nodes = collect(root)?;
    let (nodes, meta_blocks, part_blocks) = layout(nodes)?;
    let label = volume_label(root);
    let mut out = File::create(dest).with_context(|| format!("create {}", dest.display()))?;

    let leading = leading_sectors(&label, part_blocks, meta_blocks);
    out.write_all(&leading)?;
    let mut cursor = leading.len() as u64;

    let meta_len = u64::from(meta_blocks) * SECTOR;
    let meta_fe = file_entry(
        PARTITION_START as u32,
        250,
        1,
        meta_len,
        &extent_bytes(meta_len, META_BODY, 0)?,
        1,
    );
    let mirror_fe = file_entry(
        (PARTITION_START + 1) as u32,
        251,
        1,
        meta_len,
        &extent_bytes(meta_len, META_BODY + meta_blocks, 0)?,
        2,
    );
    write_sector(&mut out, &mut cursor, &meta_fe)?;
    write_sector(&mut out, &mut cursor, &mirror_fe)?;
    pad_to(
        &mut out,
        &mut cursor,
        (PARTITION_START + u64::from(META_BODY)) * SECTOR,
    )?;

    let body = metadata_body(&nodes, meta_blocks)?;
    out.write_all(&body).context("write UDF metadata")?;
    cursor += body.len() as u64;
    out.write_all(&body).context("write UDF metadata mirror")?;
    cursor += body.len() as u64;

    let mut files: Vec<usize> = (0..nodes.len()).filter(|&i| !nodes[i].dir).collect();
    files.sort_by_key(|&i| nodes[i].data_block);
    for idx in files {
        let node = &nodes[idx];
        if node.size == 0 {
            continue;
        }
        let at = (PARTITION_START + u64::from(node.data_block)) * SECTOR;
        pad_to(&mut out, &mut cursor, at)?;
        copy_file(&node.src, &mut out, node.size)?;
        cursor += node.size;
        let span = u64::from(node.data_blocks) * SECTOR;
        pad_to(&mut out, &mut cursor, at + span)?;
    }

    let avdp_at = (PARTITION_START + u64::from(part_blocks)) * SECTOR;
    pad_to(&mut out, &mut cursor, avdp_at)?;
    let avdp = avdp_sector(PARTITION_START + u64::from(part_blocks));
    out.write_all(&avdp)?;
    Ok(())
}

/// Hybrid ISO 9660 + Joliet + UDF 1.02 via `hdiutil`. macOS only.
pub fn write_dvd_hybrid(staging: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        bail!("destination {} already exists", dest.display());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = staging;
        bail!(
            "DVD ISO images are built with macOS `hdiutil makehybrid -iso -joliet -udf -udf-version 1.02` \
             (ISO 9660 + Joliet + UDF 1.02). This system does not have hdiutil, so no image was written."
        );
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/hdiutil")
            .args([
                "makehybrid",
                "-iso",
                "-joliet",
                "-udf",
                "-udf-version",
                "1.02",
                "-o",
            ])
            .arg(dest)
            .arg(staging)
            .status()
            .context("run hdiutil makehybrid")?;
        if !status.success() {
            bail!("hdiutil makehybrid failed ({status})");
        }
        Ok(())
    }
}

fn collect(root: &Path) -> Result<Vec<Node>> {
    let mut nodes = vec![Node::dir(String::new(), root.to_path_buf())];
    collect_into(root, 0, &mut nodes)?;
    Ok(nodes)
}

fn collect_into(dir: &Path, parent: usize, nodes: &mut Vec<Node>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.contains('\0') {
            continue;
        }
        let ft = ent.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = ent.path();
        if ft.is_dir() {
            let idx = nodes.len();
            nodes.push(Node::dir(name.into_owned(), path.clone()));
            nodes[parent].children.push(idx);
            collect_into(&path, idx, nodes)?;
        } else if ft.is_file() {
            let size = ent.metadata()?.len();
            let idx = nodes.len();
            nodes.push(Node::file(name.into_owned(), path, size));
            nodes[parent].children.push(idx);
        }
    }
    Ok(())
}

fn layout(mut nodes: Vec<Node>) -> Result<(Vec<Node>, u32, u32)> {
    let mut next = 1u32; // block 0 is the file set descriptor
    for node in &mut nodes {
        node.fe_block = next;
        next += 1;
    }
    for i in 0..nodes.len() {
        if !nodes[i].dir {
            continue;
        }
        let payload = fid_payload_len(&nodes, i);
        let blocks = (payload as u32).div_ceil(SECTOR as u32).max(1);
        nodes[i].fid_block = next;
        nodes[i].fid_blocks = blocks;
        next += blocks;
    }
    let raw = next;
    let meta_blocks = raw.div_ceil(ALLOC_UNIT) * ALLOC_UNIT;
    for i in 0..nodes.len() {
        if nodes[i].dir {
            nodes[i].fid_bytes = build_fids(&nodes, i);
        }
    }
    let mut data_at = META_BODY + meta_blocks * 2;
    for node in &mut nodes {
        if node.dir {
            continue;
        }
        node.data_block = data_at;
        node.data_blocks = u32::try_from(node.size.div_ceil(SECTOR)).unwrap_or(u32::MAX);
        data_at = data_at.saturating_add(node.data_blocks);
    }
    Ok((nodes, meta_blocks, data_at))
}

fn fid_payload_len(nodes: &[Node], dir: usize) -> usize {
    let mut n = encoded_fid_len("");
    for &child in &nodes[dir].children {
        n += encoded_fid_len(&nodes[child].name);
    }
    n
}

fn encoded_fid_len(name: &str) -> usize {
    let raw = 16 + 2 + 1 + 1 + 16 + 2 + encode_ident(name).len();
    raw.div_ceil(4) * 4
}

fn build_fids(nodes: &[Node], dir: usize) -> Vec<u8> {
    let mut out = Vec::new();
    // Parent. The root's parent is itself.
    let parent = if dir == 0 {
        0
    } else {
        parent_of(nodes, dir).unwrap_or(0)
    };
    out.extend(fid_bytes("", nodes[parent].fe_block, 1, 0x0A));
    for &child in &nodes[dir].children {
        let chars = if nodes[child].dir { 0x02 } else { 0x00 };
        out.extend(fid_bytes(
            &nodes[child].name,
            nodes[child].fe_block,
            1,
            chars,
        ));
    }
    out
}

fn parent_of(nodes: &[Node], child: usize) -> Option<usize> {
    nodes.iter().position(|n| n.children.contains(&child))
}

fn metadata_body(nodes: &[Node], meta_blocks: u32) -> Result<Vec<u8>> {
    let mut body = vec![0u8; meta_blocks as usize * SECTOR as usize];
    let fsd = file_set_descriptor(abs_meta(0), nodes[0].fe_block);
    place(&mut body, 0, &fsd);
    for (i, node) in nodes.iter().enumerate() {
        let loc = abs_meta(u64::from(node.fe_block));
        let fe = if node.dir {
            let len = node.fid_bytes.len() as u64;
            file_entry(
                loc,
                4,
                1,
                len,
                &long_ad(node.fid_bytes.len() as u32, node.fid_block, 1),
                16 + i as u64,
            )
        } else if node.size == 0 {
            file_entry(loc, 5, 1, 0, &[], 16 + i as u64)
        } else {
            let ads = extent_bytes(node.size, node.data_block, 0)?;
            file_entry(loc, 5, 1, node.size, &ads, 16 + i as u64)
        };
        if fe.len() > SECTOR as usize {
            bail!("file entry for {} does not fit in one sector", node.name);
        }
        place(&mut body, node.fe_block, &fe);
        if node.dir {
            let off = node.fid_block as usize * SECTOR as usize;
            let end = off + node.fid_bytes.len();
            if end > body.len() {
                bail!("directory table does not fit in the metadata partition");
            }
            body[off..end].copy_from_slice(&node.fid_bytes);
        }
    }
    Ok(body)
}

fn abs_meta(logical: u64) -> u32 {
    u32::try_from(PARTITION_START + u64::from(META_BODY) + logical).unwrap_or(u32::MAX)
}

fn place(body: &mut [u8], block: u32, bytes: &[u8]) {
    let off = block as usize * SECTOR as usize;
    let n = bytes.len().min(SECTOR as usize);
    body[off..off + n].copy_from_slice(&bytes[..n]);
}

fn leading_sectors(label: &str, part_blocks: u32, meta_blocks: u32) -> Vec<u8> {
    let mut image = vec![0u8; PARTITION_START as usize * SECTOR as usize];
    write_vrs(&mut image);
    write_vds(&mut image, MAIN_VDS, part_blocks, label);
    write_vds(&mut image, RESERVE_VDS, part_blocks, label);
    write_lvid(&mut image, part_blocks, meta_blocks);
    let avdp = avdp_sector(AVDP_SECTOR);
    let off = AVDP_SECTOR as usize * SECTOR as usize;
    image[off..off + avdp.len()].copy_from_slice(&avdp);
    image
}

fn write_vrs(image: &mut [u8]) {
    put_vrs(image, 16, b"BEA01");
    put_vrs(image, 17, b"NSR03");
    put_vrs(image, 18, b"TEA01");
}

fn put_vrs(image: &mut [u8], sector: u64, id: &[u8; 5]) {
    let off = sector as usize * SECTOR as usize;
    image[off + 1..off + 6].copy_from_slice(id);
    image[off + 6] = 1;
}

fn write_vds(image: &mut [u8], base: u64, part_blocks: u32, label: &str) {
    let mut pvd = vec![0u8; SECTOR as usize];
    pvd[16..20].copy_from_slice(&1u32.to_le_bytes());
    pvd[20..24].copy_from_slice(&1u32.to_le_bytes());
    put_dstring(&mut pvd[24..56], label);
    put_dstring(&mut pvd[72..200], label);
    seal(&mut pvd, 1, base as u32);
    stamp(image, base, &pvd);

    let mut pd = vec![0u8; SECTOR as usize];
    pd[16..20].copy_from_slice(&1u32.to_le_bytes());
    pd[22..24].copy_from_slice(&0u16.to_le_bytes());
    put_regid(&mut pd[24..56], b"+NSR03");
    pd[184..188].copy_from_slice(&1u32.to_le_bytes()); // read-only
    pd[188..192].copy_from_slice(&(PARTITION_START as u32).to_le_bytes());
    pd[192..196].copy_from_slice(&part_blocks.to_le_bytes());
    seal(&mut pd, 5, (base + 1) as u32);
    stamp(image, base + 1, &pd);

    let mut lvd = vec![0u8; SECTOR as usize];
    lvd[16..20].copy_from_slice(&1u32.to_le_bytes());
    put_dstring(&mut lvd[84..212], label);
    lvd[212..216].copy_from_slice(&2048u32.to_le_bytes());
    put_regid(&mut lvd[216..248], b"*OSTA UDF Compliant");
    lvd[240..242].copy_from_slice(&0x0250u16.to_le_bytes());
    lvd[248..264].copy_from_slice(&long_ad(SECTOR as u32, 0, 1));
    lvd[264..268].copy_from_slice(&70u32.to_le_bytes());
    lvd[268..272].copy_from_slice(&2u32.to_le_bytes());
    put_regid(&mut lvd[272..304], b"*bdmount");
    // integrity sequence: LVID + terminating descriptor
    lvd[432..436].copy_from_slice(&(2 * SECTOR as u32).to_le_bytes());
    lvd[436..440].copy_from_slice(&(LVID_SECTOR as u32).to_le_bytes());
    lvd[440..446].copy_from_slice(&[1, 6, 1, 0, 0, 0]); // type 1, partition 0, vol seq 1
    write_metadata_map(&mut lvd[446..510]);
    seal(&mut lvd, 6, (base + 2) as u32);
    stamp(image, base + 2, &lvd);

    let mut usd = vec![0u8; SECTOR as usize];
    usd[16..20].copy_from_slice(&1u32.to_le_bytes());
    seal(&mut usd, 7, (base + 3) as u32);
    stamp(image, base + 3, &usd);

    let mut td = vec![0u8; SECTOR as usize];
    seal(&mut td, 8, (base + 4) as u32);
    stamp(image, base + 4, &td);
}

fn write_metadata_map(dst: &mut [u8]) {
    dst[0] = 2;
    dst[1] = 64;
    put_regid(&mut dst[4..36], b"*UDF Metadata Partition");
    dst[36..38].copy_from_slice(&1u16.to_le_bytes());
    // physical partition number, metadata FE block, mirror FE block
    dst[38..40].copy_from_slice(&0u16.to_le_bytes());
    dst[40..44].copy_from_slice(&0u32.to_le_bytes());
    dst[44..48].copy_from_slice(&1u32.to_le_bytes());
    dst[48..52].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    dst[52..56].copy_from_slice(&ALLOC_UNIT.to_le_bytes());
    dst[56..58].copy_from_slice(&(ALLOC_UNIT as u16).to_le_bytes());
    dst[58] = 1; // duplicate metadata
}

fn write_lvid(image: &mut [u8], part_blocks: u32, meta_blocks: u32) {
    let mut lvid = vec![0u8; SECTOR as usize];
    lvid[28..32].copy_from_slice(&1u32.to_le_bytes()); // closed
    lvid[32..36].copy_from_slice(&(SECTOR as u32).to_le_bytes());
    lvid[36..40].copy_from_slice(&((LVID_SECTOR + 1) as u32).to_le_bytes());
    lvid[72..76].copy_from_slice(&2u32.to_le_bytes());
    lvid[76..80].copy_from_slice(&46u32.to_le_bytes());
    // free space 0, 0 then sizes
    lvid[88..92].copy_from_slice(&part_blocks.to_le_bytes());
    lvid[92..96].copy_from_slice(&meta_blocks.to_le_bytes());
    put_regid(&mut lvid[96..128], b"*bdmount");
    lvid[136..138].copy_from_slice(&0x0250u16.to_le_bytes());
    lvid[138..140].copy_from_slice(&0x0250u16.to_le_bytes());
    lvid[140..142].copy_from_slice(&0x0250u16.to_le_bytes());
    seal(&mut lvid, 9, LVID_SECTOR as u32);
    stamp(image, LVID_SECTOR, &lvid);

    let mut td = vec![0u8; SECTOR as usize];
    seal(&mut td, 8, (LVID_SECTOR + 1) as u32);
    stamp(image, LVID_SECTOR + 1, &td);
}

fn avdp_sector(location: u64) -> Vec<u8> {
    let mut buf = vec![0u8; SECTOR as usize];
    let main = extent_ad(16 * SECTOR as u32, MAIN_VDS as u32);
    let reserve = extent_ad(16 * SECTOR as u32, RESERVE_VDS as u32);
    buf[16..24].copy_from_slice(&main);
    buf[24..32].copy_from_slice(&reserve);
    seal(&mut buf, 2, location as u32);
    buf
}

fn file_set_descriptor(location: u32, root_block: u32) -> Vec<u8> {
    let mut buf = vec![0u8; SECTOR as usize];
    buf[28..30].copy_from_slice(&3u16.to_le_bytes());
    buf[30..32].copy_from_slice(&3u16.to_le_bytes());
    buf[32..36].copy_from_slice(&1u32.to_le_bytes());
    buf[36..40].copy_from_slice(&1u32.to_le_bytes());
    buf[400..416].copy_from_slice(&long_ad(SECTOR as u32, root_block, 1));
    seal(&mut buf, 256, location);
    buf
}

fn file_entry(
    location: u32,
    file_type: u8,
    flags: u16,
    info_len: u64,
    ads: &[u8],
    unique: u64,
) -> Vec<u8> {
    let mut buf = vec![0u8; 176 + ads.len()];
    buf[20..22].copy_from_slice(&4u16.to_le_bytes());
    buf[24..26].copy_from_slice(&1u16.to_le_bytes());
    buf[27] = file_type;
    buf[34..36].copy_from_slice(&flags.to_le_bytes());
    buf[48..50].copy_from_slice(&1u16.to_le_bytes());
    buf[56..64].copy_from_slice(&info_len.to_le_bytes());
    buf[64..72].copy_from_slice(&info_len.div_ceil(SECTOR).to_le_bytes());
    buf[160..168].copy_from_slice(&unique.to_le_bytes());
    buf[172..176].copy_from_slice(&(ads.len() as u32).to_le_bytes());
    buf[176..].copy_from_slice(ads);
    seal(&mut buf, 261, location);
    buf
}

fn fid_bytes(name: &str, block: u32, part: u16, chars: u8) -> Vec<u8> {
    let ident = encode_ident(name);
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_le_bytes());
    body.push(chars);
    body.push(ident.len() as u8);
    body.extend_from_slice(&long_ad(SECTOR as u32, block, part));
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&ident);
    while (body.len() + 16) % 4 != 0 {
        body.push(0);
    }
    let mut out = vec![0u8; 16 + body.len()];
    out[16..].copy_from_slice(&body);
    seal(&mut out, 257, 0);
    out
}

fn encode_ident(name: &str) -> Vec<u8> {
    if name.is_empty() {
        return Vec::new();
    }
    let bytes = name.as_bytes();
    if bytes.iter().all(|b| b.is_ascii()) {
        let mut v = Vec::with_capacity(1 + bytes.len());
        v.push(8);
        v.extend_from_slice(bytes);
        v
    } else {
        let mut v = Vec::with_capacity(1 + name.chars().count() * 2);
        v.push(16);
        for ch in name.chars() {
            let cp = ch as u32;
            let u = u16::try_from(cp).unwrap_or(0x3F);
            v.extend_from_slice(&u.to_be_bytes());
        }
        v
    }
}

/// Split a byte range into long_ads. Extent length is 30 bits, so a
/// multi-gigabyte stream needs more than one descriptor.
fn extent_bytes(size: u64, mut block: u32, part: u16) -> Result<Vec<u8>> {
    let mut ads = Vec::new();
    let mut left = size;
    // Largest multiple of the sector size that fits in 30 bits.
    const MAX: u64 = 0x3FE0_0000;
    while left > 0 {
        let n = left.min(MAX);
        let n32 = u32::try_from(n).context("extent longer than a long_ad")?;
        ads.extend_from_slice(&long_ad(n32, block, part));
        let sectors = n.div_ceil(SECTOR);
        block = block.saturating_add(u32::try_from(sectors).unwrap_or(u32::MAX));
        left -= n;
    }
    if 176 + ads.len() > SECTOR as usize {
        bail!("file needs more allocation descriptors than fit in one file entry");
    }
    Ok(ads)
}

fn long_ad(len: u32, block: u32, part: u16) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&(len & 0x3FFF_FFFF).to_le_bytes());
    out[4..8].copy_from_slice(&block.to_le_bytes());
    out[8..10].copy_from_slice(&part.to_le_bytes());
    out
}

fn extent_ad(len: u32, location: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&len.to_le_bytes());
    out[4..8].copy_from_slice(&location.to_le_bytes());
    out
}

fn put_dstring(field: &mut [u8], text: &str) {
    let bytes = text.as_bytes();
    let n = bytes.len().min(field.len().saturating_sub(2));
    if n == 0 {
        return;
    }
    field[0] = 8;
    field[1..1 + n].copy_from_slice(&bytes[..n]);
    field[field.len() - 1] = (1 + n) as u8;
}

fn put_regid(field: &mut [u8], ident: &[u8]) {
    let n = ident.len().min(23);
    if field.len() >= 1 + n {
        field[1..1 + n].copy_from_slice(&ident[..n]);
    }
}

fn seal(buf: &mut [u8], tag_id: u16, location: u32) {
    let crc_len = (buf.len() - 16) as u16;
    buf[0..2].copy_from_slice(&tag_id.to_le_bytes());
    buf[2..4].copy_from_slice(&3u16.to_le_bytes());
    buf[4] = 0;
    buf[5] = 0;
    buf[6..8].copy_from_slice(&1u16.to_le_bytes());
    let crc = crc16(&buf[16..16 + crc_len as usize]);
    buf[8..10].copy_from_slice(&crc.to_le_bytes());
    buf[10..12].copy_from_slice(&crc_len.to_le_bytes());
    buf[12..16].copy_from_slice(&location.to_le_bytes());
    let sum = buf[..16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |acc, (_, b)| acc.wrapping_add(*b));
    buf[4] = sum;
}

/// CRC-16/XMODEM (poly 0x1021, init 0): the ECMA-167 descriptor CRC.
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn stamp(image: &mut [u8], sector: u64, bytes: &[u8]) {
    let off = sector as usize * SECTOR as usize;
    image[off..off + bytes.len()].copy_from_slice(bytes);
}

fn volume_label(root: &Path) -> String {
    let raw = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "BLURAY".into());
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_uppercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() == 30 {
            break;
        }
    }
    if out.is_empty() { "BLURAY".into() } else { out }
}

fn write_sector(out: &mut File, cursor: &mut u64, bytes: &[u8]) -> Result<()> {
    let mut sector = vec![0u8; SECTOR as usize];
    let n = bytes.len().min(SECTOR as usize);
    sector[..n].copy_from_slice(&bytes[..n]);
    out.write_all(&sector)?;
    *cursor += SECTOR;
    Ok(())
}

fn pad_to(out: &mut File, cursor: &mut u64, target: u64) -> Result<()> {
    if *cursor > target {
        bail!("UDF layout cursor {cursor} passed target {target}");
    }
    let mut left = target - *cursor;
    let zeros = [0u8; 8192];
    while left > 0 {
        let n = left.min(zeros.len() as u64) as usize;
        out.write_all(&zeros[..n])?;
        left -= n as u64;
        *cursor += n as u64;
    }
    Ok(())
}

fn copy_file(src: &Path, out: &mut File, size: u64) -> Result<()> {
    let mut input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let copied = io::copy(&mut input, out).with_context(|| format!("copy {}", src.display()))?;
    if copied != size {
        bail!("{} changed size while it was being imaged", src.display());
    }
    Ok(())
}

impl Node {
    fn dir(name: String, src: PathBuf) -> Self {
        Self {
            name,
            src,
            size: 0,
            dir: true,
            children: Vec::new(),
            fe_block: 0,
            fid_block: 0,
            fid_blocks: 0,
            fid_bytes: Vec::new(),
            data_block: 0,
            data_blocks: 0,
        }
    }

    fn file(name: String, src: PathBuf, size: u64) -> Self {
        Self {
            name,
            src,
            size,
            dir: false,
            children: Vec::new(),
            fe_block: 0,
            fid_block: 0,
            fid_blocks: 0,
            fid_bytes: Vec::new(),
            data_block: 0,
            data_blocks: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rawudf::RawUdf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn crc16_matches_xmodem_check_value() {
        assert_eq!(crc16(b"123456789"), 0x31C3);
    }

    #[test]
    fn udf250_image_roundtrips_through_the_disc_reader() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("bdmount-udf-src-{n}"));
        let iso = std::env::temp_dir().join(format!("bdmount-udf-{n}.iso"));
        fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        fs::create_dir_all(root.join("BDMV/CLIPINF")).unwrap();
        fs::write(root.join("BDMV/index.bdmv"), b"INDX0200-test").unwrap();
        let payload: Vec<u8> = (0..3000).map(|i| (i % 251) as u8).collect();
        fs::write(root.join("BDMV/STREAM/00000.m2ts"), &payload).unwrap();
        fs::write(root.join("BDMV/CLIPINF/empty.clpi"), b"").unwrap();
        for i in 0..40 {
            fs::write(root.join(format!("BDMV/CLIPINF/C{i:02}.clpi")), [i]).unwrap();
        }

        write_udf250(&root, &iso).unwrap();
        let iso_bytes = fs::read(&iso).unwrap();
        assert_eq!(&iso_bytes[17 * 2048 + 1..17 * 2048 + 6], b"NSR03");
        // Domain revision 0x0250 sits in the LVD entity-id suffix.
        let lvd = 34 * 2048;
        assert_eq!(&iso_bytes[lvd + 240..lvd + 242], &0x0250u16.to_le_bytes());

        let mut udf = RawUdf::open(&iso).unwrap();
        assert!(udf.has_bdmv(), "reader should see BDMV/index.bdmv");
        assert_eq!(
            udf.read_at("BDMV/index.bdmv", 0, 64).unwrap(),
            b"INDX0200-test"
        );
        assert_eq!(
            udf.read_at("BDMV/STREAM/00000.m2ts", 0, 4000).unwrap(),
            payload
        );
        assert_eq!(udf.file_size("BDMV/CLIPINF/empty.clpi").unwrap(), 0);
        assert_eq!(
            udf.read_at("BDMV/CLIPINF/C39.clpi", 0, 4).unwrap(),
            vec![39]
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&iso);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn dvd_hybrid_explains_missing_hdiutil() {
        let err = write_dvd_hybrid(Path::new("."), Path::new("/tmp/bdmount-no-such-output.iso"))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("hdiutil"), "{msg}");
        assert!(msg.contains("macOS"), "{msg}");
        assert!(msg.contains("1.02"), "{msg}");
    }
}

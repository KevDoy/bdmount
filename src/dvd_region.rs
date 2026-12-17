//! DVD-Video region mask and RCE (`SPRM(20)`) patches.
//!
//! VMG byte `0x23` is the region mask: a set bit blocks that region, and
//! `0x00` allows every region. RCE navigation reads player region from
//! `SPRM(20)` inside PGC command tables. Those reads are rewritten to an
//! immediate, or the wrong-region jump is replaced with eight zero bytes.
//! Command slots are never inserted, deleted, or reordered, so `Goto` line
//! numbers stay valid.
//!
//! Command layout follows the DVD virtual-machine instruction word (8 bytes,
//! big-endian immediates). IFO table offsets follow the VMGI / VTSI layouts
//! documented by [oxideav-dvd](https://github.com/OxideAV/oxideav-dvd) (MIT).

use anyhow::{Result, bail};

use crate::media::{is_vmg_header, is_vts_header};

/// Byte offset of the VMG region mask inside `VIDEO_TS.IFO` / `.BUP`.
pub const REGION_BYTE: usize = 0x23;

/// `SPRM(20)` — player region. Bit `i` set means the player is region `i + 1`.
pub const SPRM_REGION: u8 = 20;
/// Register-selector byte for [`SPRM_REGION`] (`0x80 + 20`).
const SPRM_REGION_BYTE: u8 = 0x80 + SPRM_REGION;

const FP_PGC: usize = 0x84;
const VMGM_PGCI_UT: usize = 0xC8;
const VTS_PGCIT: usize = 0xCC;
const VTSM_PGCI_UT: usize = 0xD0;
const PGC_CMD_OFF: usize = 0xE4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RceReport {
    pub commands: usize,
    pub rewritten: usize,
    pub nops: usize,
    pub warnings: Vec<String>,
}

/// Regions still allowed by a VMG mask (`bit set` = blocked). Region numbers
/// are 1-based.
pub fn allowed_regions(mask: u8) -> Vec<u8> {
    (1..=8u8).filter(|r| mask & (1 << (r - 1)) == 0).collect()
}

/// Value to write in place of `SPRM(20)`.
///
/// One bit is set: bit 0 is region 1, matching a player that reports its
/// region in `SPRM(20)`. `--dvd-region` wins. Otherwise the lowest region
/// the original mask still allows is used.
pub fn choose_sprm20(mask: u8, target: Option<u8>) -> (u16, Vec<String>) {
    let mut warnings = Vec::new();
    let allowed = allowed_regions(mask);
    let region = if let Some(t) = target {
        if !(1..=8).contains(&t) {
            warnings.push(format!(
                "DVD region {t} is outside 1-8; using region 1 for SPRM(20)"
            ));
            1
        } else {
            if mask & (1 << (t - 1)) != 0 {
                warnings.push(format!(
                    "disc region mask {mask:#04x} blocks region {t}; SPRM(20) will still read as region {t}"
                ));
            }
            t
        }
    } else if allowed.len() == 1 {
        allowed[0]
    } else if allowed.is_empty() {
        warnings.push(format!(
            "disc region mask {mask:#04x} blocks every region; using region 1 for SPRM(20)"
        ));
        1
    } else {
        let list = allowed
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "disc region mask {mask:#04x} allows regions {list}; using region {} for SPRM(20). Pass --dvd-region to choose.",
            allowed[0]
        ));
        allowed[0]
    };
    (1u16 << (region - 1), warnings)
}

/// Require `DVDVIDEO-VMG` and set byte [`REGION_BYTE`] to `0x00`.
/// Returns the previous mask.
pub fn clear_region_mask(buf: &mut [u8]) -> Result<u8> {
    if !is_vmg_header(buf) || buf.len() <= REGION_BYTE {
        bail!("not a VIDEO_TS.IFO/BUP (missing DVDVIDEO-VMG header)");
    }
    let old = buf[REGION_BYTE];
    buf[REGION_BYTE] = 0;
    Ok(old)
}

pub fn region_mask(buf: &[u8]) -> Result<u8> {
    if !is_vmg_header(buf) || buf.len() <= REGION_BYTE {
        bail!("not a VIDEO_TS.IFO/BUP (missing DVDVIDEO-VMG header)");
    }
    Ok(buf[REGION_BYTE])
}

/// Patch every PGC command table in a VMG or VTS IFO/BUP.
///
/// `spoof` is the immediate written over `SPRM(20)` reads (see [`choose_sprm20`]).
/// The file length and the pre/post/cell counts stay the same.
pub fn patch_rce(buf: &mut [u8], spoof: u16) -> Result<RceReport> {
    let mut report = RceReport {
        commands: 0,
        rewritten: 0,
        nops: 0,
        warnings: Vec::new(),
    };
    if is_vmg_header(buf) {
        if let Some(off) = be_u32_at(buf, FP_PGC) {
            patch_pgc(buf, off as usize, spoof, &mut report);
        }
        if let Some(off) = be_u32_at(buf, VMGM_PGCI_UT) {
            patch_pgci_ut(buf, off as usize, spoof, &mut report);
        }
    } else if is_vts_header(buf) {
        if let Some(off) = be_u32_at(buf, VTS_PGCIT) {
            patch_pgcit(buf, off as usize, spoof, &mut report);
        }
        if let Some(off) = be_u32_at(buf, VTSM_PGCI_UT) {
            patch_pgci_ut(buf, off as usize, spoof, &mut report);
        }
    } else {
        bail!("IFO does not start with DVDVIDEO-VMG or DVDVIDEO-VTS");
    }
    Ok(report)
}

fn be_u16_at(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn be_u32_at(buf: &[u8], off: usize) -> Option<u32> {
    let v = u32::from_be_bytes(buf.get(off..off + 4)?.try_into().ok()?);
    if v == 0 { None } else { Some(v) }
}

fn patch_pgci_ut(buf: &mut [u8], ut: usize, spoof: u16, report: &mut RceReport) {
    let Some(n) = be_u16_at(buf, ut) else {
        report.warnings.push("PGCI unit table is truncated".into());
        return;
    };
    for i in 0..n as usize {
        let srp = ut + 8 + i * 8;
        let Some(lu_off) = be_u32_at(buf, srp + 4) else {
            continue;
        };
        patch_pgcit(buf, ut + lu_off as usize, spoof, report);
    }
}

fn patch_pgcit(buf: &mut [u8], table: usize, spoof: u16, report: &mut RceReport) {
    let Some(n) = be_u16_at(buf, table) else {
        report
            .warnings
            .push("PGC information table is truncated".into());
        return;
    };
    for i in 0..n as usize {
        let srp = table + 8 + i * 8;
        let Some(pgc_off) = be_u32_at(buf, srp + 4) else {
            continue;
        };
        patch_pgc(buf, table + pgc_off as usize, spoof, report);
    }
}

fn patch_pgc(buf: &mut [u8], pgc: usize, spoof: u16, report: &mut RceReport) {
    let Some(cmd_rel) = be_u16_at(buf, pgc + PGC_CMD_OFF) else {
        return;
    };
    if cmd_rel == 0 {
        return;
    }
    let table = pgc + cmd_rel as usize;
    let Some(pre) = be_u16_at(buf, table) else {
        report
            .warnings
            .push("PGC command table is truncated".into());
        return;
    };
    let Some(post) = be_u16_at(buf, table + 2) else {
        return;
    };
    let Some(cell) = be_u16_at(buf, table + 4) else {
        return;
    };
    let total = pre as usize + post as usize + cell as usize;
    if total > 128 {
        report
            .warnings
            .push("PGC command table claims more than 128 commands; left unchanged".into());
        return;
    }
    let bytes = total * 8;
    if buf.len() < table + 8 + bytes {
        report
            .warnings
            .push("PGC command table extends past the end of the IFO; left unchanged".into());
        return;
    }
    let base = table + 8;
    patch_list(buf, base, pre as usize, spoof, report);
    patch_list(buf, base + pre as usize * 8, post as usize, spoof, report);
    patch_list(
        buf,
        base + (pre as usize + post as usize) * 8,
        cell as usize,
        spoof,
        report,
    );
}

fn patch_list(buf: &mut [u8], start: usize, count: usize, spoof: u16, report: &mut RceReport) {
    if count == 0 {
        return;
    }
    report.commands += count;
    let mut cmds = vec![[0u8; 8]; count];
    for (i, cmd) in cmds.iter_mut().enumerate() {
        let off = start + i * 8;
        cmd.copy_from_slice(&buf[off..off + 8]);
    }
    let mut sprm_movs = vec![false; count];
    for (i, cmd) in cmds.iter_mut().enumerate() {
        match rewrite(cmd, spoof) {
            Rewrite::SprmMov => {
                sprm_movs[i] = true;
                report.rewritten += 1;
            }
            Rewrite::Rewritten => report.rewritten += 1,
            Rewrite::Ambiguous(detail) => report.warnings.push(format!(
                "ambiguous RCE pattern: {detail}; left that command unchanged so line numbers stay intact"
            )),
            Rewrite::None => {}
        }
    }

    let mut region_before = vec![[false; 16]; count];
    let mut state = [false; 16];
    for (i, cmd) in cmds.iter().enumerate() {
        region_before[i] = state;
        if cmd[0] >> 5 == 3 {
            let op = cmd[0] & 0x0F;
            if (1..=0x0B).contains(&op) {
                let dst = (cmd[3] & 0x0F) as usize;
                let imm = u16::from_be_bytes([cmd[4], cmd[5]]);
                let direct = cmd[0] & 0x10 != 0;
                if sprm_movs[i] && op == 1 && direct && imm == spoof {
                    state[dst] = true;
                } else {
                    state[dst] = false;
                }
            }
        }
    }

    let mut nop_at = vec![false; count];
    for i in 0..count {
        let Some((lhs, line)) = cond_goto(&cmds[i]) else {
            if is_region_reg_compare(&cmds[i], &region_before[i]) {
                report.warnings.push(
                    "ambiguous RCE pattern: region compare is not an immediate Goto; jump left in place"
                        .into(),
                );
            }
            continue;
        };
        if !region_before[i][lhs as usize] {
            continue;
        }
        if line == 0 || line as usize > count {
            report.warnings.push(format!(
                "ambiguous RCE pattern: Goto line {line} is outside the {count}-command list"
            ));
            continue;
        }
        let target = line as usize - 1;
        let target_trap = is_trap(&cmds[target]) || target == i;
        let fall_trap = i + 1 < count && is_trap(&cmds[i + 1]);
        if target_trap && fall_trap {
            report.warnings.push(
                "ambiguous RCE pattern: both the Goto target and the fall-through are region traps; neither jump was removed"
                    .into(),
            );
        } else if target_trap {
            nop_at[i] = true;
        } else if fall_trap {
            nop_at[i + 1] = true;
        }
    }

    for (i, cmd) in cmds.iter_mut().enumerate() {
        if nop_at[i] {
            *cmd = [0; 8];
            report.nops += 1;
        }
        let off = start + i * 8;
        buf[off..off + 8].copy_from_slice(cmd);
    }
}

fn is_region_reg_compare(cmd: &[u8; 8], region: &[bool; 16]) -> bool {
    // Type 0 with a compare that is not an immediate Goto (handled above).
    if cmd[0] >> 5 != 0 {
        return false;
    }
    let cmp_op = (cmd[1] >> 4) & 0x07;
    if cmp_op == 0 || cmd[1] & 0x80 != 0 {
        return false;
    }
    let lhs = cmd[3];
    lhs <= 15 && region[lhs as usize]
}

enum Rewrite {
    None,
    Rewritten,
    /// `Mov` of `SPRM(20)` into a GPRM. The destination is recovered from the
    /// rewritten command; the slot is what later region compares key off.
    SprmMov,
    Ambiguous(&'static str),
}

fn rewrite(cmd: &mut [u8; 8], spoof: u16) -> Rewrite {
    let ty = cmd[0] >> 5;
    let set_direct = cmd[0] & 0x10 != 0;
    let cmp_direct = cmd[1] & 0x80 != 0;
    let set_op = cmd[0] & 0x0F;
    let hi = (spoof >> 8) as u8;
    let lo = spoof as u8;

    match ty {
        3 if !set_direct && cmd[5] == SPRM_REGION_BYTE => {
            if set_op == 2 {
                return Rewrite::Ambiguous("Swap with SPRM(20) has no immediate form");
            }
            if !(1..=0x0B).contains(&set_op) {
                return Rewrite::None;
            }
            cmd[0] |= 0x10;
            cmd[4] = hi;
            cmd[5] = lo;
            if set_op == 1 {
                Rewrite::SprmMov
            } else {
                Rewrite::Rewritten
            }
        }
        2 if !set_direct && matches!(set_op, 2 | 3) && cmd[3] == SPRM_REGION_BYTE => {
            cmd[0] |= 0x10;
            cmd[2] = hi;
            cmd[3] = lo;
            Rewrite::Rewritten
        }
        4 => {
            let set_sprm = !set_direct && cmd[3] == SPRM_REGION_BYTE;
            let cmp_sprm = !cmp_direct && cmd[5] == SPRM_REGION_BYTE;
            if !set_sprm && !cmp_sprm {
                return Rewrite::None;
            }
            let sprm_mov = set_sprm && set_op == 1;
            if set_sprm {
                cmd[0] |= 0x10;
                cmd[2] = hi;
                cmd[3] = lo;
            }
            if cmp_sprm {
                cmd[1] |= 0x80;
                cmd[4] = hi;
                cmd[5] = lo;
            }
            if sprm_mov {
                Rewrite::SprmMov
            } else {
                Rewrite::Rewritten
            }
        }
        5 | 6 => {
            let set_sprm = !set_direct && cmd[3] == SPRM_REGION_BYTE;
            let cmp_sprm = !cmp_direct && cmd[5] == SPRM_REGION_BYTE;
            let lhs_sprm = ty == 5 && !cmp_direct && cmd[4] == SPRM_REGION_BYTE;
            if lhs_sprm {
                return Rewrite::Ambiguous(
                    "SPRM(20) is the compare left-hand register and cannot become an immediate",
                );
            }
            if set_sprm && cmp_sprm {
                return Rewrite::Ambiguous(
                    "SPRM(20) is both the set source and the compare source; making both immediate is an illegal encoding",
                );
            }
            if set_sprm {
                let sprm_mov = set_op == 1;
                cmd[0] |= 0x10;
                cmd[2] = hi;
                cmd[3] = lo;
                if sprm_mov {
                    return Rewrite::SprmMov;
                }
                return Rewrite::Rewritten;
            }
            if cmp_sprm {
                cmd[1] |= 0x80;
                cmd[4] = hi;
                cmd[5] = lo;
                return Rewrite::Rewritten;
            }
            Rewrite::None
        }
        0 if !cmp_direct && (cmd[3] == SPRM_REGION_BYTE || cmd[5] == SPRM_REGION_BYTE) => {
            if cmd[3] == SPRM_REGION_BYTE {
                return Rewrite::Ambiguous(
                    "SPRM(20) is the compare left-hand register of a Goto/Break",
                );
            }
            cmd[1] |= 0x80;
            cmd[4] = hi;
            cmd[5] = lo;
            Rewrite::Rewritten
        }
        _ => Rewrite::None,
    }
}

/// Conditional `Goto` with an immediate right-hand side.
/// Returns `(GPRM index, 1-based line)`.
fn cond_goto(cmd: &[u8; 8]) -> Option<(u8, u8)> {
    if cmd[0] >> 5 != 0 || cmd[1] & 0x0F != 1 {
        return None;
    }
    let cmp_op = (cmd[1] >> 4) & 0x07;
    if cmp_op == 0 || cmd[1] & 0x80 == 0 {
        return None;
    }
    let lhs = cmd[3];
    if lhs > 15 {
        return None;
    }
    Some((lhs, cmd[7]))
}

fn is_trap(cmd: &[u8; 8]) -> bool {
    // Exit, or JumpSS to First Play (the usual RCE loop).
    if cmd[0] == 0x30 {
        let sub = cmd[1] & 0x0F;
        if sub == 1 {
            return true;
        }
        if sub == 6 && (cmd[5] >> 4) & 0x03 == 0 {
            return true;
        }
    }
    // Break.
    cmd[0] >> 5 == 0 && cmd[1] & 0x0F == 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be_u16(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_be_bytes());
    }
    fn be_u32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    fn vmg_with_pre(cmds: &[[u8; 8]]) -> Vec<u8> {
        let pgc = 0x100usize;
        let cmd_rel = 0xECusize;
        let table = pgc + cmd_rel;
        let mut buf = vec![0u8; table + 8 + cmds.len() * 8];
        buf[..12].copy_from_slice(b"DVDVIDEO-VMG");
        buf[REGION_BYTE] = 0xFE;
        be_u32(&mut buf, FP_PGC, pgc as u32);
        be_u16(&mut buf, pgc + PGC_CMD_OFF, cmd_rel as u16);
        be_u16(&mut buf, table, cmds.len() as u16);
        be_u16(&mut buf, table + 6, (8 + cmds.len() * 8 - 1) as u16);
        for (i, c) in cmds.iter().enumerate() {
            let off = table + 8 + i * 8;
            buf[off..off + 8].copy_from_slice(c);
        }
        // Sentinel just before the command table must not move.
        buf[table - 1] = 0xAB;
        buf
    }

    #[test]
    fn region_mask_byte_is_cleared_in_ifo_and_bup() {
        let mut ifo = vec![0u8; 0x200];
        ifo[..12].copy_from_slice(b"DVDVIDEO-VMG");
        ifo[REGION_BYTE] = 0xFE;
        ifo[REGION_BYTE - 1] = 0x11;
        ifo[REGION_BYTE + 1] = 0x22;
        let mut bup = ifo.clone();
        assert_eq!(clear_region_mask(&mut ifo).unwrap(), 0xFE);
        assert_eq!(clear_region_mask(&mut bup).unwrap(), 0xFE);
        assert_eq!(ifo[REGION_BYTE], 0);
        assert_eq!(bup[REGION_BYTE], 0);
        assert_eq!(ifo[REGION_BYTE - 1], 0x11);
        assert_eq!(ifo[REGION_BYTE + 1], 0x22);
        assert_eq!(&ifo[..12], b"DVDVIDEO-VMG");
        assert!(clear_region_mask(&mut ifo[..12]).is_err());
        let mut vts = vec![0u8; 0x40];
        vts[..12].copy_from_slice(b"DVDVIDEO-VTS");
        assert!(clear_region_mask(&mut vts).is_err());
    }

    #[test]
    fn allowed_region_comes_from_the_mask_or_the_target() {
        assert_eq!(allowed_regions(0xFE), vec![1]);
        assert_eq!(choose_sprm20(0xFE, None).0, 0x0001);
        assert_eq!(choose_sprm20(0xFD, None).0, 0x0002);
        assert!(choose_sprm20(0xFE, None).1.is_empty());
        let (value, warnings) = choose_sprm20(0xFC, None);
        assert_eq!(value, 0x0001);
        assert!(warnings.iter().any(|w| w.contains("allows regions")));
        let (value, warnings) = choose_sprm20(0xFE, Some(2));
        assert_eq!(value, 0x0002);
        assert!(warnings.iter().any(|w| w.contains("blocks region 2")));
    }

    #[test]
    fn rce_sprm20_is_rewritten_and_the_trap_is_nopped_in_place() {
        // 1. Mov GPRM0, SPRM(20)
        // 2. if GPRM0 == 1 Goto 4
        // 3. Exit                         (wrong-region fall-through)
        // 4. LinkPGCN 1                   (kept)
        // 5. illegal dual SPRM(20) compare (left unchanged, warning)
        let mov = [0x61, 0x00, 0x00, 0x00, 0x00, SPRM_REGION_BYTE, 0x00, 0x00];
        let goto = [0x00, 0xA1, 0x00, 0x00, 0x00, 0x01, 0x00, 0x04];
        let exit = [0x30, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let link = [0x20, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];
        let ambiguous = [
            0xA1,
            0x20,
            0x00,
            SPRM_REGION_BYTE,
            0x00,
            SPRM_REGION_BYTE,
            0x00,
            0x00,
        ];
        let mut ifo = vmg_with_pre(&[mov, goto, exit, link, ambiguous]);
        let before = ifo.clone();
        let report = patch_rce(&mut ifo, 0x0001).unwrap();

        assert_eq!(
            ifo.len(),
            before.len(),
            "command stream must not grow or shrink"
        );
        assert_eq!(report.commands, 5);
        assert_eq!(report.rewritten, 1);
        assert_eq!(report.nops, 1);
        assert!(
            report.warnings.iter().any(|w| w.contains("ambiguous")),
            "{:?}",
            report.warnings
        );

        let table = 0x100 + 0xEC;
        assert_eq!(ifo[table - 1], 0xAB);
        assert_eq!(
            &ifo[table..table + 8],
            &before[table..table + 8],
            "counts stay put"
        );
        let cmd = |i: usize| &ifo[table + 8 + i * 8..table + 16 + i * 8];
        assert_eq!(cmd(0), &[0x71, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00]);
        assert_eq!(cmd(1), &goto);
        assert_eq!(cmd(2), &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(cmd(3), &link);
        assert_eq!(cmd(4), &ambiguous);
        // Untouched bytes outside the command words stay put.
        assert_eq!(&ifo[..table], &before[..table]);
        assert_eq!(ifo[REGION_BYTE], 0xFE, "patch_rce does not clear the mask");
    }

    #[test]
    fn rce_walks_vts_menu_and_title_pgcs_without_moving_commands() {
        // Menu PGCI unit table at 0x200, title PGCI at 0x400.
        // Each holds one PGC whose single pre-command reads SPRM(20).
        let mov = [0x61, 0x00, 0x00, 0x0F, 0x00, SPRM_REGION_BYTE, 0x00, 0x00];
        let pgc_bytes = 0xECusize + 8 + 8;
        let mut buf = vec![0u8; 0x400 + 16 + pgc_bytes];
        buf[..12].copy_from_slice(b"DVDVIDEO-VTS");
        be_u32(&mut buf, VTSM_PGCI_UT, 0x200);
        be_u32(&mut buf, VTS_PGCIT, 0x400);

        // UT: 1 language unit at offset 16. LU: 1 PGC at offset 16.
        be_u16(&mut buf, 0x200, 1);
        be_u32(&mut buf, 0x200 + 12, 16);
        be_u16(&mut buf, 0x210, 1);
        be_u32(&mut buf, 0x210 + 12, 16);
        let menu_pgc = 0x210 + 16;
        be_u16(&mut buf, menu_pgc + PGC_CMD_OFF, 0xEC);
        be_u16(&mut buf, menu_pgc + 0xEC, 1);
        buf[menu_pgc + 0xEC + 8..menu_pgc + 0xEC + 16].copy_from_slice(&mov);

        be_u16(&mut buf, 0x400, 1);
        be_u32(&mut buf, 0x400 + 12, 16);
        let title_pgc = 0x410;
        be_u16(&mut buf, title_pgc + PGC_CMD_OFF, 0xEC);
        be_u16(&mut buf, title_pgc + 0xEC, 1);
        buf[title_pgc + 0xEC + 8..title_pgc + 0xEC + 16].copy_from_slice(&mov);

        let before = buf.clone();
        let report = patch_rce(&mut buf, 0x0001).unwrap();
        assert_eq!(buf.len(), before.len());
        assert_eq!(report.commands, 2);
        assert_eq!(report.rewritten, 2);
        assert_eq!(report.nops, 0);
        let expect = [0x71, 0x00, 0x00, 0x0F, 0x00, 0x01, 0x00, 0x00];
        assert_eq!(&buf[menu_pgc + 0xEC + 8..menu_pgc + 0xEC + 16], &expect);
        assert_eq!(&buf[title_pgc + 0xEC + 8..title_pgc + 0xEC + 16], &expect);
        // Headers (counts) unchanged.
        assert_eq!(
            &buf[menu_pgc + 0xEC..menu_pgc + 0xEC + 8],
            &before[menu_pgc + 0xEC..menu_pgc + 0xEC + 8]
        );
        assert_eq!(
            &buf[title_pgc + 0xEC..title_pgc + 0xEC + 8],
            &before[title_pgc + 0xEC..title_pgc + 0xEC + 8]
        );
    }

    #[test]
    fn an_exit_that_is_not_an_rce_trap_stays() {
        let exit = [0x30, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut ifo = vmg_with_pre(&[exit]);
        let before = ifo.clone();
        let report = patch_rce(&mut ifo, 1).unwrap();
        assert_eq!(ifo, before);
        assert_eq!(report.nops, 0);
        assert_eq!(report.rewritten, 0);
    }
}

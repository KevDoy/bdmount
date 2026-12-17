//! DiskArbitration hooks and tray eject.
//!
//! **Mount claim:** while `bdmount` is running we dissent macOS mounting a
//! Blu-ray (`IOBDMedia`). DVD/CD media (`IODVDMedia` / `IOCDMedia`) is always
//! approved — including AVCHD (a BDMV tree on DVD media). Start `bdmount`
//! *before* inserting the Blu-ray.
//!
//! **Tray eject:** `DADiskEject` on a whole disk we claimed. Never eject a
//! pass-through DVD/CD. Do not go through Finder unmount of UDF.
//!
//! **Unmount approval:** only used by `watch` (disabled in `mount` mode).
//!
//! The IOKit and DiskArbitration calls live in [`apple`] and are macOS-only.
//! Other targets get stubs so the HDMV region unit tests can build.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpticalClass {
    BluRay,
    Dvd,
    Cd,
    Unknown,
}

/// Whether we dissent a UDF/ISO mount. `has_bdmv` is consulted only when
/// the IOKit class is unknown. Known DVD/CD always pass through, even with BDMV.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn should_dissent(kind: &str, class: OpticalClass, has_bdmv: bool) -> bool {
    if kind != "udf" && kind != "cd9660" {
        return false;
    }
    match class {
        OpticalClass::BluRay => true,
        OpticalClass::Dvd | OpticalClass::Cd => false,
        OpticalClass::Unknown => has_bdmv,
    }
}

#[cfg(target_os = "macos")]
#[path = "da_apple.rs"]
mod apple;

#[cfg(target_os = "macos")]
pub use apple::{
    all_claimed_bsd_names, claim_bsd, claimed_bsd_names, claimed_whole_disks,
    eject_after_release_filter, install_claim_hook, install_eject_hook, optical_class_for_bsd,
};

/// Stubs for non-macOS builds. `cargo test` runs the MovieObject parser here;
/// drive claim and eject stay on macOS.
#[cfg(not(target_os = "macos"))]
mod fallback {
    use super::OpticalClass;
    use anyhow::{Result, bail};

    pub fn claimed_bsd_names() -> Vec<String> {
        Vec::new()
    }
    pub fn all_claimed_bsd_names() -> Vec<String> {
        Vec::new()
    }
    pub fn claimed_whole_disks() -> Vec<String> {
        Vec::new()
    }
    pub fn claim_bsd(_bsd: impl Into<String>) {}
    pub fn install_claim_hook() {}
    pub fn optical_class_for_bsd(_bsd: &str) -> OpticalClass {
        OpticalClass::Unknown
    }
    pub fn install_eject_hook() {}
    pub fn eject_after_release_filter(_only: Option<&str>) -> Result<Vec<String>> {
        bail!("eject is only available on macOS")
    }
}

#[cfg(not(target_os = "macos"))]
pub use fallback::{
    all_claimed_bsd_names, claim_bsd, claimed_bsd_names, claimed_whole_disks,
    eject_after_release_filter, install_claim_hook, install_eject_hook, optical_class_for_bsd,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dissent_only_bluray_or_unknown_bdmv() {
        assert!(should_dissent("udf", OpticalClass::BluRay, false));
        assert!(should_dissent("udf", OpticalClass::BluRay, true));
        assert!(should_dissent("cd9660", OpticalClass::BluRay, false));
        assert!(
            !should_dissent("udf", OpticalClass::Dvd, true),
            "AVCHD on DVD must pass through"
        );
        assert!(!should_dissent("udf", OpticalClass::Cd, true));
        assert!(should_dissent("udf", OpticalClass::Unknown, true));
        assert!(!should_dissent("udf", OpticalClass::Unknown, false));
        assert!(!should_dissent("hfs", OpticalClass::BluRay, true));
    }
}

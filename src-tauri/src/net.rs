//! The speed this PC's network links are running at.
//!
//! A cable in a slower port caps every copy, and the link speed shows it straight away. This
//! only sees this PC's end: not the other PC's link, or anything between switches. With more
//! than one link up, there's no reliable way to tell which one a copy uses, so all are listed.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub name: String,
    pub wifi: bool,
    /// The slower direction, if they differ. `None` if the system doesn't say.
    pub mbps: Option<u64>,
}

/// This PC's physical network links that are up, sorted by name. Empty if they can't be read.
pub fn links() -> Vec<Link> {
    let mut links = read_links();
    links.sort_by(|a, b| a.name.cmp(&b.name));
    links
}

#[cfg(target_os = "linux")]
fn read_links() -> Vec<Link> {
    links_in(std::path::Path::new("/sys/class/net"))
}

#[cfg(target_os = "linux")]
fn links_in(sys: &std::path::Path) -> Vec<Link> {
    use std::fs;
    let Ok(entries) = fs::read_dir(sys) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let dir = e.path();
            // Only real hardware has a `device`, which leaves out loopback, bridges, VPNs etc.
            if !dir.join("device").exists() || fs::read_to_string(dir.join("operstate")).ok()?.trim() != "up" {
                return None;
            }
            Some(Link {
                name: e.file_name().to_string_lossy().into_owned(),
                wifi: dir.join("wireless").exists() || dir.join("phy80211").exists(),
                // Wi-Fi drivers usually don't report one, and an unknown speed can be -1.
                mbps: fs::read_to_string(dir.join("speed")).ok().and_then(|s| s.trim().parse().ok()).filter(|n| *n > 0),
            })
        })
        .collect()
}

#[cfg(windows)]
fn read_links() -> Vec<Link> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_TABLE2,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;

    /// Bits of `InterfaceAndOperStatusFlags`.
    const HARDWARE: u8 = 1 << 0;
    const FILTER: u8 = 1 << 1;

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: on success Windows points `table` at a table of `NumEntries` rows, which stays
    // valid until it's freed below. Everything kept is copied out first.
    unsafe {
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return Vec::new();
        }
        let rows = std::slice::from_raw_parts((&raw const (*table).Table).cast(), (*table).NumEntries as usize);
        let links = rows
            .iter()
            .filter(|r: &&windows_sys::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2| {
                let flags = r.InterfaceAndOperStatusFlags._bitfield;
                r.OperStatus == IfOperStatusUp
                    && (r.Type == IF_TYPE_ETHERNET_CSMACD || r.Type == IF_TYPE_IEEE80211)
                    && flags & HARDWARE != 0
                    && flags & FILTER == 0
            })
            .map(|r| {
                let len = r.Alias.iter().position(|c| *c == 0).unwrap_or(r.Alias.len());
                // Unknown speeds are all ones.
                let bps = r.TransmitLinkSpeed.min(r.ReceiveLinkSpeed);
                Link {
                    name: String::from_utf16_lossy(&r.Alias[..len]),
                    wifi: r.Type == IF_TYPE_IEEE80211,
                    mbps: (bps != 0 && bps != u64::MAX).then_some(bps / 1_000_000),
                }
            })
            .collect();
        FreeMibTable(table.cast());
        links
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_links() -> Vec<Link> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_links_works_here() {
        for l in links() {
            assert!(!l.name.is_empty());
            assert_ne!(l.mbps, Some(0));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lists_only_physical_links_that_are_up() {
        let dir = tempfile::tempdir().unwrap();
        let add = |name: &str, real: bool, wifi: bool, state: &str, speed: Option<&str>| {
            let d = dir.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("operstate"), format!("{state}\n")).unwrap();
            if real {
                std::fs::create_dir(d.join("device")).unwrap();
            }
            if wifi {
                std::fs::create_dir(d.join("wireless")).unwrap();
            }
            if let Some(s) = speed {
                std::fs::write(d.join("speed"), format!("{s}\n")).unwrap();
            }
        };
        add("eth0", true, false, "up", Some("2500"));
        add("eth1", true, false, "down", Some("-1"));
        add("eth2", true, false, "up", Some("-1"));
        add("wlan0", true, true, "up", None);
        add("docker0", false, false, "up", Some("10000"));

        let mut found = links_in(dir.path());
        found.sort_by(|a, b| a.name.cmp(&b.name));
        let link = |name: &str, wifi, mbps| Link { name: name.into(), wifi, mbps };
        assert_eq!(found, [link("eth0", false, Some(2500)), link("eth2", false, None), link("wlan0", true, None)]);
    }
}

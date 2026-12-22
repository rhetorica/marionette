//! What Linux tells us: the device ids of the login, and our own resource use.

use std::fs;
use std::time::Duration;

/// `mac` and `id0` as the Linux viewers compute them. The Third-Party Viewer
/// Policy wants the machine's real ones.
pub fn login_ids() -> (String, String) {
    let mut adapters: Vec<(u32, [u8; 6])> = fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let read = |name| fs::read_to_string(entry.path().join(name)).ok();
            Some((read("ifindex")?.trim().parse().ok()?, parse_mac(read("address")?.trim())?))
        })
        .collect();
    adapters.sort_unstable();
    let mac = adapters
        .first()
        .map_or("0".repeat(32), |(_, mac)| format!("{:x}", md5::compute(mac)));

    let disk = fs::read_dir("/dev/disk/by-uuid")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .unwrap_or_default();
    (mac, format!("{:x}", md5::compute(disk)))
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes: Vec<u8> = text.split(':').map(|b| u8::from_str_radix(b, 16)).collect::<Result<_, _>>().ok()?;
    let mac: [u8; 6] = bytes.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

pub fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default()
}

/// Resident memory in kB, and the CPU time used since the start.
pub fn usage() -> Option<(u64, Duration)> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let rss = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let rss = rss.trim().trim_end_matches("kB").trim().parse().ok()?;
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    // The name in brackets may hold spaces; utime and stime are fields 14 and 15.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let ticks: u64 = fields.next()?.parse::<u64>().ok()? + fields.next()?.parse::<u64>().ok()?;
    // USER_HZ is 100 on every Linux architecture Rust's tier 1 covers.
    Some((rss, Duration::from_millis(ticks * 10)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_adapter_addresses() {
        assert_eq!(parse_mac("02:00:5e:10:00:ff"), Some([2, 0, 0x5e, 0x10, 0, 0xff]));
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac(""), None);
    }

    #[test]
    fn reads_own_usage() {
        assert!(usage().is_some_and(|(rss, _)| rss > 0));
    }
}

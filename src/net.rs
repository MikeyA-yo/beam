use std::net::{IpAddr, Ipv4Addr};

/// Interface names that usually belong to virtual adapters the phone can't reach
/// (WSL, Hyper-V, VirtualBox, VMware, Docker). They are listed last, not hidden.
const VIRTUAL_HINTS: &[&str] = &[
    "vethernet",
    "virtualbox",
    "vbox",
    "vmware",
    "vmnet",
    "docker",
    "wsl",
    "hyper-v",
    "loopback",
];

/// LAN IPv4 candidates for this machine, best first. Empty if detection fails.
pub fn lan_candidates() -> Vec<Ipv4Addr> {
    match local_ip_address::list_afinet_netifas() {
        Ok(ifaces) => rank(ifaces),
        Err(e) => {
            tracing::debug!("listing network interfaces failed: {e}");
            Vec::new()
        }
    }
}

/// Filters out addresses a phone can't use and orders the rest: physical adapters
/// before virtual ones, then 192.168/16, 10/8, 172.16/12, anything else.
pub fn rank(ifaces: Vec<(String, IpAddr)>) -> Vec<Ipv4Addr> {
    let mut found: Vec<(bool, u8, Ipv4Addr)> = Vec::new();
    for (name, ip) in ifaces {
        let IpAddr::V4(v4) = ip else { continue };
        if v4.is_loopback()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_broadcast()
            || v4.is_multicast()
        {
            continue;
        }
        if found.iter().any(|(_, _, seen)| *seen == v4) {
            continue;
        }
        let lname = name.to_lowercase();
        let is_virtual = is_own_hotspot(v4) || VIRTUAL_HINTS.iter().any(|h| lname.contains(h));
        found.push((is_virtual, range_rank(v4), v4));
    }
    // Stable sort keeps the OS order within a bucket.
    found.sort_by_key(|(is_virtual, rank, _)| (*is_virtual, *rank));
    found.into_iter().map(|(_, _, ip)| ip).collect()
}

fn range_rank(ip: Ipv4Addr) -> u8 {
    match ip.octets() {
        [192, 168, ..] => 0,
        [10, ..] => 1,
        [172, b, ..] if (16..=31).contains(&b) => 2,
        _ => 3,
    }
}

/// This PC's own hotspot, if it's on (Windows always uses 192.168.137.x).
/// Only phones on that hotspot can use it, and Beam shows it separately.
pub fn is_own_hotspot(ip: Ipv4Addr) -> bool {
    ip.octets()[..3] == [192, 168, 137]
}

/// The address to put in the main QR code: the best one that isn't this
/// PC's own hotspot.
pub fn main_address(ranked: &[Ipv4Addr]) -> Option<Ipv4Addr> {
    ranked.iter().copied().find(|ip| !is_own_hotspot(*ip))
}

/// How often Beam looks at the PC's addresses, to notice it changed network.
pub const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Checks in a row a new set of addresses must hold before it counts.
/// Switching Wi-Fi passes through a moment with no address, or a half-set
/// one, and showing a QR code for that would only confuse.
const SETTLE_CHECKS: u32 = 2;
/// Longer for "no network at all", since that's what every switch looks
/// like for a few seconds.
const OFFLINE_CHECKS: u32 = 5;

/// Decides when the PC's addresses have really changed, from what
/// [`lan_candidates`] returns every [`CHECK_EVERY`].
pub struct Settle {
    current: Vec<Ipv4Addr>,
    pending: Option<(Vec<Ipv4Addr>, u32)>,
}

impl Settle {
    pub fn new(current: Vec<Ipv4Addr>) -> Self {
        Self {
            current,
            pending: None,
        }
    }

    /// Returns the new addresses once they have held long enough.
    pub fn observe(&mut self, seen: Vec<Ipv4Addr>) -> Option<Vec<Ipv4Addr>> {
        if seen == self.current {
            self.pending = None;
            return None;
        }
        let count = match &mut self.pending {
            Some((pending, count)) if *pending == seen => {
                *count += 1;
                *count
            }
            _ => {
                self.pending = Some((seen.clone(), 1));
                1
            }
        };
        let needed = if seen.is_empty() {
            OFFLINE_CHECKS
        } else {
            SETTLE_CHECKS
        };
        if count < needed {
            return None;
        }
        self.pending = None;
        self.current = seen.clone();
        Some(seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }

    #[test]
    fn skips_loopback_link_local_and_ipv6() {
        let got = rank(vec![
            ("lo".into(), v4("127.0.0.1")),
            ("eth".into(), v4("169.254.10.2")),
            ("eth".into(), "fe80::1".parse().unwrap()),
            ("wifi".into(), v4("192.168.1.5")),
        ]);
        assert_eq!(got, vec!["192.168.1.5".parse::<Ipv4Addr>().unwrap()]);
    }

    #[test]
    fn prefers_private_ranges_in_order() {
        let got = rank(vec![
            ("a".into(), v4("100.64.0.3")),
            ("b".into(), v4("172.20.0.4")),
            ("c".into(), v4("10.0.0.2")),
            ("d".into(), v4("192.168.43.10")),
        ]);
        let want: Vec<Ipv4Addr> = ["192.168.43.10", "10.0.0.2", "172.20.0.4", "100.64.0.3"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn virtual_adapters_go_last() {
        let got = rank(vec![
            ("vEthernet (WSL)".into(), v4("192.168.80.1")),
            ("Wi-Fi".into(), v4("10.1.2.3")),
        ]);
        assert_eq!(got[0], "10.1.2.3".parse::<Ipv4Addr>().unwrap());
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn this_pcs_own_hotspot_goes_last() {
        // Its adapter has an ordinary-looking name ("Local Area Connection* 2").
        let got = rank(vec![
            ("Local Area Connection* 2".into(), v4("192.168.137.1")),
            ("Wi-Fi".into(), v4("10.170.132.127")),
        ]);
        assert_eq!(got[0], "10.170.132.127".parse::<Ipv4Addr>().unwrap());
        assert_eq!(got[1], "192.168.137.1".parse::<Ipv4Addr>().unwrap());
    }

    fn ips(list: &[&str]) -> Vec<Ipv4Addr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn main_address_skips_this_pcs_hotspot() {
        assert_eq!(
            main_address(&ips(&["192.168.137.1", "10.0.0.4"])),
            Some("10.0.0.4".parse().unwrap())
        );
        assert_eq!(main_address(&ips(&["192.168.137.1"])), None);
        assert_eq!(main_address(&[]), None);
    }

    #[test]
    fn settle_ignores_no_change() {
        let mut s = Settle::new(ips(&["192.168.1.5"]));
        for _ in 0..10 {
            assert_eq!(s.observe(ips(&["192.168.1.5"])), None);
        }
    }

    #[test]
    fn settle_waits_for_a_new_network_to_hold() {
        let mut s = Settle::new(ips(&["192.168.1.5"]));
        assert_eq!(s.observe(ips(&["10.0.0.9"])), None);
        assert_eq!(s.observe(ips(&["10.0.0.9"])), Some(ips(&["10.0.0.9"])));
        // Reported once, not again on every check.
        assert_eq!(s.observe(ips(&["10.0.0.9"])), None);
    }

    #[test]
    fn settle_ignores_a_blip() {
        let mut s = Settle::new(ips(&["192.168.1.5"]));
        assert_eq!(s.observe(ips(&["10.0.0.9"])), None);
        assert_eq!(s.observe(ips(&["192.168.1.5"])), None);
        // The blip is forgotten: starting over takes two checks again.
        assert_eq!(s.observe(ips(&["10.0.0.9"])), None);
        assert_eq!(s.observe(ips(&["10.0.0.9"])), Some(ips(&["10.0.0.9"])));
    }

    #[test]
    fn settle_rides_out_the_gap_while_switching_wifi() {
        let mut s = Settle::new(ips(&["192.168.1.5"]));
        // A few seconds with no address, as when Windows changes networks.
        for _ in 0..OFFLINE_CHECKS - 1 {
            assert_eq!(s.observe(Vec::new()), None);
        }
        assert_eq!(s.observe(ips(&["10.0.0.9"])), None);
        assert_eq!(s.observe(ips(&["10.0.0.9"])), Some(ips(&["10.0.0.9"])));
    }

    #[test]
    fn settle_reports_being_offline_after_a_while() {
        let mut s = Settle::new(ips(&["192.168.1.5"]));
        for _ in 0..OFFLINE_CHECKS - 1 {
            assert_eq!(s.observe(Vec::new()), None);
        }
        assert_eq!(s.observe(Vec::new()), Some(Vec::new()));
        // And back online.
        assert_eq!(s.observe(ips(&["192.168.1.5"])), None);
        assert_eq!(
            s.observe(ips(&["192.168.1.5"])),
            Some(ips(&["192.168.1.5"]))
        );
    }

    #[test]
    fn dedups() {
        let got = rank(vec![
            ("a".into(), v4("192.168.1.5")),
            ("b".into(), v4("192.168.1.5")),
        ]);
        assert_eq!(got.len(), 1);
    }
}

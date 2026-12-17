use std::net::IpAddr;
use std::str::FromStr;

use hyper::HeaderMap;

#[derive(Clone, Debug)]
pub struct ProxyCidr {
    address: IpAddr,
    prefix: u32,
}

impl FromStr for ProxyCidr {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = value.trim().split_once('/').ok_or("expected IP/prefix")?;
        let address: IpAddr = address.parse().map_err(|_| "invalid proxy address")?;
        let width = if address.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.parse().map_err(|_| "invalid CIDR prefix")?;
        if prefix > width {
            return Err("CIDR prefix out of range");
        }
        Ok(Self { address, prefix })
    }
}

impl ProxyCidr {
    fn contains(&self, peer: IpAddr) -> bool {
        let common = match (self.address, peer) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
            (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
            _ => return false,
        };
        common >= self.prefix
    }

    pub fn cloudflare() -> impl Iterator<Item = Self> {
        [
            "173.245.48.0/20",
            "103.21.244.0/22",
            "103.22.200.0/22",
            "103.31.4.0/22",
            "141.101.64.0/18",
            "108.162.192.0/18",
            "190.93.240.0/20",
            "188.114.96.0/20",
            "197.234.240.0/22",
            "198.41.128.0/17",
            "162.158.0.0/15",
            "104.16.0.0/13",
            "104.24.0.0/14",
            "172.64.0.0/13",
            "131.0.72.0/22",
            "2400:cb00::/32",
            "2606:4700::/32",
            "2803:f800::/32",
            "2405:b500::/32",
            "2405:8100::/32",
            "2a06:98c0::/29",
            "2c0f:f248::/32",
        ]
        .into_iter()
        .map(|range| range.parse().expect("valid Cloudflare CIDR"))
    }
}

pub(super) fn client_ip(peer: IpAddr, trusted: &[ProxyCidr], headers: &HeaderMap) -> IpAddr {
    let peer = peer.to_canonical();
    if !trusted.iter().any(|range| range.contains(peer)) {
        return peer;
    }
    let mut values = headers.get_all("cf-connecting-ip").iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(peer),
        _ => peer,
    }
}

pub(super) fn setup_peer(peer: IpAddr) -> bool {
    match peer.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || matches!(ip.octets(), [100, 64..=127, _, _])
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidrs_match_only_their_family_and_prefix() {
        for bad in [
            "",
            "127.0.0.1",
            "x/32",
            "10.0.0.1/33",
            "::/129",
            "::/-1",
            "::/32/64",
        ] {
            assert!(bad.parse::<ProxyCidr>().is_err(), "{bad}");
        }
        for (range, inside, outside) in [
            ("0.0.0.0/0", "203.0.113.1", "::1"),
            ("::/0", "2001:db8::1", "192.0.2.1"),
            ("192.0.2.1/32", "192.0.2.1", "192.0.2.2"),
            ("2001:db8::1/128", "2001:db8::1", "2001:db8::2"),
            ("10.0.0.1/21", "10.0.7.255", "10.0.8.0"),
            ("2001:db8::/47", "2001:db8:1::1", "2001:db8:2::"),
        ] {
            let cidr: ProxyCidr = range.parse().unwrap();
            assert!(cidr.contains(inside.parse().unwrap()));
            assert!(!cidr.contains(outside.parse().unwrap()));
        }
    }

    #[test]
    fn only_cloudflare_peers_supply_a_single_valid_client_address() {
        let trusted = ProxyCidr::cloudflare().collect::<Vec<_>>();
        for (peer, visitor) in [
            ("::ffff:173.245.63.255", "192.0.2.1"),
            ("2606:4700::1", "2001:db8::1"),
        ] {
            let peer: IpAddr = peer.parse().unwrap();
            let mut headers = HeaderMap::new();
            for value in ["", "invalid", "192.0.2.1:443", "192.0.2.1, 192.0.2.2"] {
                headers.insert("cf-connecting-ip", value.parse().unwrap());
                assert_eq!(client_ip(peer, &trusted, &headers), peer.to_canonical());
            }
            headers.insert("cf-connecting-ip", visitor.parse().unwrap());
            assert_eq!(client_ip(peer, &trusted, &headers).to_string(), visitor);
            assert_eq!(client_ip(peer, &[], &headers), peer.to_canonical());
            headers.append("cf-connecting-ip", visitor.parse().unwrap());
            assert_eq!(client_ip(peer, &trusted, &headers), peer.to_canonical());
        }
    }

    #[test]
    fn setup_accepts_only_local_peers() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.0.1",
            "169.254.1.2",
            "100.64.0.0",
            "100.127.255.255",
            "::1",
            "::ffff:10.0.0.1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(setup_peer(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "100.63.255.255",
            "100.128.0.0",
            "172.32.0.1",
            "8.8.8.8",
            "2606:4700::1",
            "::ffff:8.8.8.8",
            "::",
        ] {
            assert!(!setup_peer(ip.parse().unwrap()), "{ip}");
        }
    }
}

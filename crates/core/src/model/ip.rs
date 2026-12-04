//! Canonical IPv4/IPv6 keys and normalized CIDR prefix ranges.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Strictly family-separated numeric IP address (`V4` orders before `V6`).
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub enum IpKey {
    /// IPv4 address stored in host-order `u32` (big-endian network bits).
    V4(u32),
    /// IPv6 address stored in host-order `u128` (big-endian network bits).
    V6(u128),
}

/// Inclusive normalized IPv4 or IPv6 CIDR network prefix (host bits are masked to zero).
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub struct CidrRange {
    /// Normalized network base address with host bits cleared.
    pub net: IpKey,
    /// Prefix length in bits (`0..=32` for IPv4, `0..=128` for IPv6).
    pub prefix_len: u8,
}

impl std::fmt::Display for IpKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::V4(v) => Ipv4Addr::from(v).fmt(f),
            Self::V6(v) => Ipv6Addr::from(v).fmt(f),
        }
    }
}

impl IpKey {
    /// Parse an IPv4 or IPv6 string (using [`std::net::IpAddr`] syntax).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.parse().ok()? {
            IpAddr::V4(v) => Self::V4(v.into()),
            IpAddr::V6(v) => Self::V6(v.into()),
        })
    }

    /// Format in canonical textual IP notation.
    pub fn format(self) -> String {
        self.to_string()
    }

    /// Return `true` if this address is IPv4.
    pub fn is_v4(self) -> bool {
        matches!(self, Self::V4(_))
    }

    /// Return `true` if this address is IPv6.
    pub fn is_v6(self) -> bool {
        !self.is_v4()
    }
}

impl CidrRange {
    /// Parse a CIDR string such as `"10.0.0.0/8"` or `"2001:db8::/32"`.
    pub fn parse(s: &str) -> Option<Self> {
        let (net, len) = s.split_once('/')?;
        if !len.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Self::new(IpKey::parse(net)?, len.parse().ok()?)
    }

    /// Construct a normalized CIDR range, masking host bits in `net` to zero.
    ///
    /// Returns `None` if `prefix_len` exceeds 32 (for IPv4) or 128 (for IPv6).
    pub fn new(net: IpKey, prefix_len: u8) -> Option<Self> {
        let range = Self { net, prefix_len };
        if prefix_len > if net.is_v4() { 32 } else { 128 } {
            return None;
        }
        Some(Self {
            net: range.bounds().0,
            prefix_len,
        })
    }

    /// Return the inclusive `(first, last)` IP address bounds of this network prefix.
    pub fn bounds(self) -> (IpKey, IpKey) {
        match self.net {
            IpKey::V4(v) => {
                let mask = u32::MAX
                    .checked_shl(32u32.saturating_sub(self.prefix_len.into()))
                    .unwrap_or(0);
                (IpKey::V4(v & mask), IpKey::V4(v | !mask))
            }
            IpKey::V6(v) => {
                let mask = u128::MAX
                    .checked_shl(128u32.saturating_sub(self.prefix_len.into()))
                    .unwrap_or(0);
                (IpKey::V6(v & mask), IpKey::V6(v | !mask))
            }
        }
    }

    /// Return `true` if `ip` belongs to the same address family and falls within this prefix.
    pub fn contains(self, ip: IpKey) -> bool {
        let (lo, hi) = self.bounds();
        (lo..=hi).contains(&ip)
    }
}

#[cfg(test)]
#[path = "ip.test.rs"]
mod tests;

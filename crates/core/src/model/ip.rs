//! Canonical IPv4/IPv6 keys and normalized CIDR prefix ranges.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Strictly family-separated numeric IP address.
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub enum IpKey {
    V4(u32),
    V6(u128),
}

/// Inclusive normalized network prefix.
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub struct CidrRange {
    pub net: IpKey,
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
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.parse().ok()? {
            IpAddr::V4(v) => Self::V4(v.into()),
            IpAddr::V6(v) => Self::V6(v.into()),
        })
    }

    pub fn format(self) -> String {
        self.to_string()
    }

    pub fn is_v4(self) -> bool {
        matches!(self, Self::V4(_))
    }

    pub fn is_v6(self) -> bool {
        !self.is_v4()
    }
}

impl CidrRange {
    pub fn parse(s: &str) -> Option<Self> {
        let (net, len) = s.split_once('/')?;
        if !len.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Self::new(IpKey::parse(net)?, len.parse().ok()?)
    }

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

    pub fn contains(self, ip: IpKey) -> bool {
        let (lo, hi) = self.bounds();
        (lo..=hi).contains(&ip)
    }
}

#[cfg(test)]
#[path = "ip.test.rs"]
mod tests;

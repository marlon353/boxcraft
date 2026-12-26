//! Port forwarding and library-defined virtual networks.
use super::{Invalid, Machine};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VirtualNetworkMode {
    /// QEMU user-mode NAT on a custom subnet with DHCP and optional DNS domain.
    #[default]
    Nat,
    /// QEMU user-mode stack with `restrict=on`: DHCP and optional loopback forwards work, outbound traffic is dropped.
    Isolated,
    /// Isolated Layer-2 Ethernet segment shared only by guests attached to this named network (Linux QEMU).
    Internal,
}

impl VirtualNetworkMode {
    pub const ALL: [Self; 3] = [Self::Nat, Self::Isolated, Self::Internal];

    pub fn label(self) -> &'static str {
        match self {
            Self::Nat => "NAT",
            Self::Isolated => "Isolated",
            Self::Internal => "Internal",
        }
    }
}

impl fmt::Display for VirtualNetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nat => "nat",
            Self::Isolated => "isolated",
            Self::Internal => "internal",
        })
    }
}

impl FromStr for VirtualNetworkMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.label().eq_ignore_ascii_case(value))
            .ok_or("choose nat, isolated or internal")
    }
}

fn default_active() -> bool {
    true
}

/// A named virtual network saved in the library, referenced by machines with `Network::Named`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualNetwork {
    pub name: String,
    pub mode: VirtualNetworkMode,
    /// IPv4 CIDR subnet (e.g. `192.168.100.0/24`). Required for NAT and Isolated; optional documentation for Internal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4_subnet: Option<String>,
    /// First IPv4 address handed out by QEMU's built-in DHCP server (e.g. `192.168.100.15`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhcp_start: Option<String>,
    /// Optional IPv6 CIDR subnet (e.g. `fd00:100::/64`) for NAT and Isolated networks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6_subnet: Option<String>,
    /// Optional DNS search / DHCP domain name (e.g. `lab.internal`) for NAT and Isolated networks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_domain: Option<String>,
    /// Administrative state. Stopped networks refuse new guest starts until started again.
    #[serde(default = "default_active")]
    pub active: bool,
}

impl VirtualNetwork {
    pub const MAX_NETWORKS: usize = 64;
    pub const MAX_NAME_CHARS: usize = 40;
    pub const MAX_DOMAIN_CHARS: usize = 63;

    pub fn validate_name(name: &str) -> Result<(), Invalid> {
        let mut chars = name.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && name.len() <= Self::MAX_NAME_CHARS
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        if !valid {
            return Err(Invalid::VirtualNetwork(
                "Virtual network name must be 1–40 ASCII letters, digits, hyphens or underscores, starting with a letter or digit".into(),
            ));
        }
        Ok(())
    }

    pub fn ipv4_cidr(&self) -> Result<Option<(u32, u8)>, Invalid> {
        self.ipv4_subnet.as_deref().map(parse_ipv4_cidr).transpose()
    }

    pub fn ipv6_cidr(&self) -> Result<Option<(u128, u8)>, Invalid> {
        self.ipv6_subnet.as_deref().map(parse_ipv6_cidr).transpose()
    }

    pub fn validate(&self) -> Result<(), Invalid> {
        Self::validate_name(&self.name)?;
        let ipv4 = self.ipv4_cidr()?;
        let _ipv6 = self.ipv6_cidr()?;
        match self.mode {
            VirtualNetworkMode::Nat | VirtualNetworkMode::Isolated => {
                let Some((net, prefix)) = ipv4 else {
                    return Err(Invalid::VirtualNetwork(
                        "NAT and Isolated virtual networks require an IPv4 subnet such as 192.168.100.0/24".into(),
                    ));
                };
                if let Some(start) = &self.dhcp_start {
                    validate_dhcp_start(start, net, prefix)?;
                }
                if let Some(domain) = &self.dns_domain {
                    validate_dns_domain(domain)?;
                }
            }
            VirtualNetworkMode::Internal => {
                if self.dhcp_start.is_some() || self.dns_domain.is_some() {
                    return Err(Invalid::VirtualNetwork(
                        "Internal virtual networks are Layer-2 segments without DHCP or DNS; remove DHCP start and DNS domain".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Validate a complete library network list: valid entries, unique names, and non-overlapping IPv4/IPv6 pools.
    pub fn validate_all(networks: &[Self]) -> Result<(), Invalid> {
        if networks.len() > Self::MAX_NETWORKS {
            return Err(Invalid::VirtualNetwork(format!(
                "A library holds at most {} named virtual networks",
                Self::MAX_NETWORKS
            )));
        }
        let mut names = HashSet::new();
        let mut v4_pools: Vec<(&str, u32, u8)> = Vec::new();
        let mut v6_pools: Vec<(&str, u128, u8)> = Vec::new();
        for net in networks {
            net.validate()?;
            if !names.insert(net.name.to_ascii_lowercase()) {
                return Err(Invalid::VirtualNetwork(format!("A virtual network named {} already exists", net.name)));
            }
            if let Some((addr, prefix)) = net.ipv4_cidr()? {
                if let Some((other, _, _)) =
                    v4_pools.iter().find(|(_, o_addr, o_prefix)| ipv4_overlap((addr, prefix), (*o_addr, *o_prefix)))
                {
                    return Err(Invalid::VirtualNetwork(format!(
                        "Virtual network {} overlaps IPv4 subnet of {other}",
                        net.name
                    )));
                }
                v4_pools.push((&net.name, addr, prefix));
            }
            if let Some((addr, prefix)) = net.ipv6_cidr()? {
                if let Some((other, _, _)) =
                    v6_pools.iter().find(|(_, o_addr, o_prefix)| ipv6_overlap((addr, prefix), (*o_addr, *o_prefix)))
                {
                    return Err(Invalid::VirtualNetwork(format!(
                        "Virtual network {} overlaps IPv6 subnet of {other}",
                        net.name
                    )));
                }
                v6_pools.push((&net.name, addr, prefix));
            }
        }
        Ok(())
    }
}

fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 { 0 } else { !0u32 << (32 - prefix) }
}

fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 { 0 } else { !0u128 << (128 - prefix) }
}

fn ipv4_overlap(a: (u32, u8), b: (u32, u8)) -> bool {
    let mask = ipv4_mask(a.1.min(b.1));
    (a.0 & mask) == (b.0 & mask)
}

fn ipv6_overlap(a: (u128, u8), b: (u128, u8)) -> bool {
    let mask = ipv6_mask(a.1.min(b.1));
    (a.0 & mask) == (b.0 & mask)
}

fn parse_ipv4_cidr(text: &str) -> Result<(u32, u8), Invalid> {
    let (addr_str, prefix_str) = text
        .split_once('/')
        .ok_or_else(|| Invalid::VirtualNetwork("IPv4 subnet must use CIDR notation such as 192.168.100.0/24".into()))?;
    let addr: Ipv4Addr =
        addr_str.parse().map_err(|_| Invalid::VirtualNetwork("IPv4 subnet has an invalid IPv4 address".into()))?;
    let prefix: u8 = prefix_str
        .parse()
        .map_err(|_| Invalid::VirtualNetwork("IPv4 subnet prefix must be a number between 16 and 28".into()))?;
    if !(16..=28).contains(&prefix) {
        return Err(Invalid::VirtualNetwork("IPv4 subnet prefix must be between /16 and /28".into()));
    }
    let bits = u32::from(addr);
    let mask = ipv4_mask(prefix);
    if bits & !mask != 0 {
        return Err(Invalid::VirtualNetwork(format!(
            "IPv4 subnet {text} must use the network base address {}/{prefix}",
            Ipv4Addr::from(bits & mask)
        )));
    }
    let first_octet = addr.octets()[0];
    if first_octet == 0 || first_octet == 127 || first_octet >= 224 {
        return Err(Invalid::VirtualNetwork(
            "IPv4 subnet cannot use 0.0.0.0/8, loopback 127.0.0.0/8, multicast or reserved ranges".into(),
        ));
    }
    Ok((bits, prefix))
}

fn validate_dhcp_start(start: &str, net: u32, prefix: u8) -> Result<(), Invalid> {
    let addr: Ipv4Addr =
        start.parse().map_err(|_| Invalid::VirtualNetwork("DHCP start must be an IPv4 address".into()))?;
    let bits = u32::from(addr);
    let mask = ipv4_mask(prefix);
    let broadcast = net | !mask;
    if (bits & mask) != net {
        return Err(Invalid::VirtualNetwork(format!(
            "DHCP start {start} must lie inside {}/{prefix}",
            Ipv4Addr::from(net)
        )));
    }
    // Match QEMU SLIRP's default gateway (`net | (0x0202 & ~mask)`) and DNS (`net | (0x0203 & ~mask)`).
    let gateway = net | (0x0202 & !mask);
    let dns = net | (0x0203 & !mask);
    if bits == net || bits == broadcast || bits == gateway || bits == dns {
        return Err(Invalid::VirtualNetwork(format!(
            "DHCP start {start} conflicts with the network, broadcast, gateway ({}) or DNS ({}) address",
            Ipv4Addr::from(gateway),
            Ipv4Addr::from(dns),
        )));
    }
    Ok(())
}

fn parse_ipv6_cidr(text: &str) -> Result<(u128, u8), Invalid> {
    let (addr_str, prefix_str) = text
        .split_once('/')
        .ok_or_else(|| Invalid::VirtualNetwork("IPv6 subnet must use CIDR notation such as fd00:100::/64".into()))?;
    let addr: Ipv6Addr =
        addr_str.parse().map_err(|_| Invalid::VirtualNetwork("IPv6 subnet has an invalid IPv6 address".into()))?;
    let prefix: u8 = prefix_str
        .parse()
        .map_err(|_| Invalid::VirtualNetwork("IPv6 subnet prefix must be a number between 64 and 120".into()))?;
    if !(64..=120).contains(&prefix) {
        return Err(Invalid::VirtualNetwork("IPv6 subnet prefix must be between /64 and /120".into()));
    }
    let bits = u128::from(addr);
    let mask = ipv6_mask(prefix);
    if bits & !mask != 0 {
        return Err(Invalid::VirtualNetwork(format!(
            "IPv6 subnet {text} must use the network base address {}/{prefix}",
            Ipv6Addr::from(bits & mask)
        )));
    }
    if addr.is_unspecified() || addr.is_loopback() || addr.is_multicast() {
        return Err(Invalid::VirtualNetwork("IPv6 subnet cannot be unspecified, loopback or multicast".into()));
    }
    Ok((bits, prefix))
}

fn validate_dns_domain(domain: &str) -> Result<(), Invalid> {
    if domain.is_empty() || domain.len() > VirtualNetwork::MAX_DOMAIN_CHARS {
        return Err(Invalid::VirtualNetwork("DNS domain must be 1–63 ASCII characters".into()));
    }
    let valid = domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    if !valid {
        return Err(Invalid::VirtualNetwork(
            "DNS domain must use dot-separated ASCII letters, digits or hyphens (such as lab.internal)".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Tcp,
    Udp,
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

impl FromStr for Transport {
    type Err = Invalid;

    fn from_str(protocol: &str) -> Result<Self, Self::Err> {
        if protocol.eq_ignore_ascii_case("tcp") {
            Ok(Self::Tcp)
        } else if protocol.eq_ignore_ascii_case("udp") {
            Ok(Self::Udp)
        } else {
            Err(Invalid::ForwardFormat)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    pub protocol: Transport,
    pub host_port: u16,
    pub guest_port: u16,
}

impl Forward {
    pub const MAX_RULES: usize = 32;

    pub fn validate(&self) -> Result<(), Invalid> {
        if self.host_port < 1024 || self.guest_port == 0 {
            return Err(Invalid::ForwardPorts);
        }
        Ok(())
    }
}

impl FromStr for Forward {
    type Err = Invalid;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        fn port(input: &str) -> Result<u16, Invalid> {
            if input.is_empty() || !input.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Invalid::ForwardFormat);
            }
            input.parse().map_err(|_| Invalid::ForwardPorts)
        }
        let (protocol, ports) = input.split_once(':').ok_or(Invalid::ForwardFormat)?;
        let (host, guest) = ports.split_once(':').ok_or(Invalid::ForwardFormat)?;
        let rule = Self { protocol: protocol.parse()?, host_port: port(host)?, guest_port: port(guest)? };
        rule.validate()?;
        Ok(rule)
    }
}

impl fmt::Display for Forward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.protocol, self.host_port, self.guest_port)
    }
}

impl Machine {
    /// Rules can be staged while disconnected. Conflicts still matter when NAT is enabled later.
    pub fn validate_forwards(&self) -> Result<(), Invalid> {
        if self.forwards.len() > Forward::MAX_RULES {
            return Err(Invalid::ForwardLimit);
        }
        let mut listeners = HashSet::new();
        for rule in &self.forwards {
            rule.validate()?;
            if !listeners.insert((rule.protocol, rule.host_port)) {
                return Err(Invalid::ForwardConflict(rule.protocol, rule.host_port));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Forward, Transport};

    #[test]
    fn accepts_only_protocol_and_numeric_ports() {
        for input in [
            "",
            "tcp",
            "udp:1234",
            "tcp:0:1",
            "tcp:80:8080",
            "udp:1023:2",
            "udp:1234:0",
            "tcp:65536:80",
            "tcp:1024:65536",
            "tcp:+1234:80",
            "tcp:2222:22,hostfwd=x",
            "tcp:127.0.0.1:2222:22",
            "sctp:2222:22",
            "tcp: 2222:22",
        ] {
            assert!(input.parse::<Forward>().is_err(), "accepted {input}");
        }
        let tcp: Forward = "TCP:1024:1".parse().unwrap();
        assert_eq!(tcp.protocol, Transport::Tcp);
        assert_eq!(tcp.to_string(), "tcp:1024:1");
        assert_eq!("udp:65535:65535".parse::<Forward>().unwrap().to_string(), "udp:65535:65535");
    }

    #[test]
    fn virtual_networks_validate_subnets_dhcp_dns_and_reject_overlaps() {
        use super::{VirtualNetwork, VirtualNetworkMode};

        let lab_a = VirtualNetwork {
            name: "lab-a".into(),
            mode: VirtualNetworkMode::Nat,
            ipv4_subnet: Some("192.168.100.0/24".into()),
            dhcp_start: Some("192.168.100.15".into()),
            ipv6_subnet: Some("fd00:100::/64".into()),
            dns_domain: Some("lab-a.internal".into()),
            active: true,
        };
        let lab_b = VirtualNetwork {
            name: "lab-b".into(),
            mode: VirtualNetworkMode::Isolated,
            ipv4_subnet: Some("192.168.200.0/24".into()),
            dhcp_start: Some("192.168.200.20".into()),
            ipv6_subnet: Some("fd00:200::/64".into()),
            dns_domain: None,
            active: true,
        };
        let seg = VirtualNetwork {
            name: "seg-1".into(),
            mode: VirtualNetworkMode::Internal,
            ipv4_subnet: Some("10.55.0.0/24".into()),
            dhcp_start: None,
            ipv6_subnet: None,
            dns_domain: None,
            active: true,
        };
        VirtualNetwork::validate_all(&[lab_a.clone(), lab_b.clone(), seg.clone()]).unwrap();

        let overlap_v4 = VirtualNetwork {
            name: "overlap-v4".into(),
            ipv4_subnet: Some("192.168.100.128/25".into()),
            dhcp_start: Some("192.168.100.140".into()),
            ipv6_subnet: None,
            ..lab_a.clone()
        };
        assert!(
            VirtualNetwork::validate_all(&[lab_a.clone(), overlap_v4])
                .unwrap_err()
                .to_string()
                .contains("overlaps IPv4")
        );

        let overlap_v6 = VirtualNetwork {
            name: "overlap-v6".into(),
            ipv4_subnet: Some("192.168.201.0/24".into()),
            dhcp_start: None,
            ipv6_subnet: Some("fd00:100::/80".into()),
            ..lab_b.clone()
        };
        assert!(
            VirtualNetwork::validate_all(&[lab_a.clone(), overlap_v6])
                .unwrap_err()
                .to_string()
                .contains("overlaps IPv6")
        );

        let dup = VirtualNetwork { name: "LAB-A".into(), ..lab_b.clone() };
        assert!(
            VirtualNetwork::validate_all(&[lab_a.clone(), dup]).unwrap_err().to_string().contains("already exists")
        );

        for bad_dhcp in ["192.168.100.0", "192.168.100.2", "192.168.100.3", "192.168.100.255", "192.168.101.10"] {
            let bad = VirtualNetwork { dhcp_start: Some(bad_dhcp.into()), ..lab_a.clone() };
            assert!(bad.validate().is_err(), "accepted bad dhcp_start {bad_dhcp}");
        }
        // Wider subnets (/16) reserve QEMU SLIRP's 0x0202 gateway and 0x0203 DNS addresses.
        let wide = VirtualNetwork {
            name: "wide".into(),
            mode: VirtualNetworkMode::Nat,
            ipv4_subnet: Some("192.168.0.0/16".into()),
            dhcp_start: None,
            ipv6_subnet: None,
            dns_domain: None,
            active: true,
        };
        for reserved in ["192.168.0.0", "192.168.2.2", "192.168.2.3", "192.168.255.255"] {
            let bad = VirtualNetwork { dhcp_start: Some(reserved.into()), ..wide.clone() };
            assert!(bad.validate().is_err(), "accepted QEMU-reserved {reserved} in /16");
        }
        assert!(VirtualNetwork { dhcp_start: Some("192.168.2.15".into()), ..wide }.validate().is_ok());

        for bad in [
            VirtualNetwork { name: "bad,name".into(), ..lab_a.clone() },
            VirtualNetwork { ipv4_subnet: Some("127.0.0.0/24".into()), dhcp_start: None, ..lab_a.clone() },
            VirtualNetwork { ipv4_subnet: Some("192.168.100.1/24".into()), dhcp_start: None, ..lab_a.clone() },
            VirtualNetwork { ipv4_subnet: Some("10.0.0.0/8".into()), dhcp_start: None, ..lab_a.clone() },
            VirtualNetwork { ipv6_subnet: Some("ff02::/64".into()), ..lab_a.clone() },
            VirtualNetwork { dns_domain: Some("bad,domain".into()), ..lab_a.clone() },
            VirtualNetwork { dhcp_start: Some("10.55.0.10".into()), ..seg },
            VirtualNetwork { ipv4_subnet: None, dhcp_start: None, ..lab_a },
        ] {
            assert!(bad.validate().is_err(), "accepted {bad:?}");
        }
    }
}

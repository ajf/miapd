//! Strongly-typed domain values. Per the design brief's hard requirement
//! (§13): nothing finite and knowable a priori is passed around as a bare
//! string or primitive. Semantically distinct values never share a type.

use crate::error::TypeError;
use ipnet::Ipv6Net;
use std::fmt;
use std::net::Ipv6Addr;
use std::time::Duration;

/// An EOS interface name, e.g. `Ethernet1`. Validated non-empty; EOS itself
/// is the authority on whether the name refers to a real interface.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterfaceName(String);

impl InterfaceName {
    pub fn new(name: impl Into<String>) -> Result<Self, TypeError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(TypeError::EmptyInterfaceName);
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The Linux kernel netdev name for this EOS interface — what
    /// `SO_BINDTODEVICE`, `if_nametoindex`, and `/sys/class/net` expect
    /// on-switch. EOS CLI names and kernel names differ; the mapping
    /// below was read off a real switch's `/sys/class/net` (EOS 4.33.0F):
    /// `Ethernet1` → `et1`, `Ethernet49/1` → `et49_1`, `Vlan100` →
    /// `vlan100`, `Loopback994` → `lo994`, `Port-Channel999` → `po999`,
    /// `Management1` → `ma1`. A name matching no known prefix passes
    /// through unchanged, so an operator can also configure a raw kernel
    /// name directly.
    pub fn kernel_name(&self) -> KernelInterfaceName {
        const PREFIXES: [(&str, &str); 5] = [
            ("ethernet", "et"),
            ("management", "ma"),
            ("port-channel", "po"),
            ("loopback", "lo"),
            ("vlan", "vlan"),
        ];
        let lower = self.0.to_ascii_lowercase();
        let mapped = PREFIXES
            .iter()
            .find_map(|(eos, kernel)| {
                lower
                    .strip_prefix(eos)
                    .map(|rest| format!("{kernel}{rest}"))
            })
            .unwrap_or(lower);
        KernelInterfaceName(mapped.replace('/', "_"))
    }
}

/// A Linux kernel netdev name (`et49_1`, `vlan100`, ...) as opposed to an
/// EOS CLI [`InterfaceName`] (`Ethernet49/1`, `Vlan100`, ...) — the two
/// are semantically different strings that must never be mixed up, since
/// handing an EOS name to `SO_BINDTODEVICE`/`/sys/class/net` fails
/// silently-ish at runtime. Only constructible via
/// [`InterfaceName::kernel_name`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KernelInterfaceName(String);

impl KernelInterfaceName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KernelInterfaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An Ethernet MAC address, e.g. the upstream interface's hardware
/// address used to derive the client [`Duid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddress([u8; 6]);

impl MacAddress {
    pub fn new(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    pub fn octets(&self) -> [u8; 6] {
        self.0
    }
}

impl std::str::FromStr for MacAddress {
    type Err = TypeError;

    /// Parse the colon-separated form Linux exposes in
    /// `/sys/class/net/<netdev>/address`, e.g. `98:5d:82:a1:17:a1`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut octets = [0u8; 6];
        let parts: Vec<&str> = text.split(':').collect();
        if parts.len() != 6 {
            return Err(TypeError::MalformedMacAddress(text.to_string()));
        }
        for (octet, part) in octets.iter_mut().zip(&parts) {
            *octet = u8::from_str_radix(part, 16)
                .map_err(|_| TypeError::MalformedMacAddress(text.to_string()))?;
        }
        Ok(Self(octets))
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl fmt::Display for InterfaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The interface the DHCPv6 IA_PD client solicits on. Never valid as a
/// downstream interface, and vice versa — kept as distinct types so the
/// compiler rejects mixing them up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UpstreamInterface(InterfaceName);

impl UpstreamInterface {
    pub fn new(name: InterfaceName) -> Self {
        Self(name)
    }

    pub fn name(&self) -> &InterfaceName {
        &self.0
    }
}

impl fmt::Display for UpstreamInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// An interface that receives a delegated /64 and RA advertisement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DownstreamInterface(InterfaceName);

impl DownstreamInterface {
    pub fn new(name: InterfaceName) -> Self {
        Self(name)
    }

    pub fn name(&self) -> &InterfaceName {
        &self.0
    }
}

impl fmt::Display for DownstreamInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// A generic IPv6 prefix length (0..=128), for addresses whose length isn't
/// fixed by convention — e.g. reading back whatever is actually configured
/// on an interface during reconciliation. Distinct from [`PrefixHintLen`]
/// (a requested delegation size) and from a [`DownstreamPrefix`] (which is
/// always exactly /64).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrefixLen(u8);

impl PrefixLen {
    /// The length of every downstream prefix (design brief §4: fixed /64
    /// per downstream interface).
    pub const SLASH64: PrefixLen = PrefixLen(64);

    pub const fn new(len: u8) -> Result<Self, TypeError> {
        if len > 128 {
            return Err(TypeError::PrefixLenOutOfRange(len));
        }
        Ok(Self(len))
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

/// The requested IA_PD size hint sent to the upstream server (e.g. `/56`).
/// Distinct from the prefix length carried on an actual [`DelegatedPrefix`]
/// or [`DownstreamPrefix`], which are properties of a concrete `Ipv6Net`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrefixHintLen(u8);

impl PrefixHintLen {
    /// Valid delegation hints are narrower than or equal to a /64 (so at
    /// least one downstream /64 can be carved out) and non-zero.
    pub fn new(len: u8) -> Result<Self, TypeError> {
        if len == 0 || len > 64 {
            return Err(TypeError::InvalidPrefixHintLen(len));
        }
        Ok(Self(len))
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

/// The index of a downstream /64 within the delegated prefix: offset *n*
/// selects the *n*-th /64 in the delegation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrefixOffset(u64);

impl PrefixOffset {
    pub fn new(offset: u64) -> Self {
        Self(offset)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for PrefixOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// The host part (interface identifier) of the switch's own address within
/// a downstream /64. Explicit per-interface configuration — never assumed
/// to be `::1` (design brief §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostOffset(u64);

impl HostOffset {
    pub const DEFAULT: HostOffset = HostOffset(1);

    pub fn new(offset: u64) -> Self {
        Self(offset)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl Default for HostOffset {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The prefix delegated by the upstream DHCPv6 server for this lease, e.g.
/// `2001:db8:abcd::/56`. Never to be confused with a [`DownstreamPrefix`]
/// (a /64 carved out of one of these).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DelegatedPrefix(Ipv6Net);

impl DelegatedPrefix {
    pub fn new(net: Ipv6Net) -> Self {
        Self(net)
    }

    pub fn net(&self) -> Ipv6Net {
        self.0
    }

    pub fn prefix_len(&self) -> u8 {
        self.0.prefix_len()
    }

    /// Carve the *n*-th /64 out of this delegation, per `offset`.
    ///
    /// Bit layout of the 128-bit address: the top `prefix_len()` bits are
    /// fixed by the delegation; the next `64 - prefix_len()` bits are the
    /// offset field; the low 64 bits are the downstream /64's host part
    /// (zero for a network address).
    pub fn downstream_prefix(
        &self,
        offset: PrefixOffset,
    ) -> Result<DownstreamPrefix, crate::error::PlannerError> {
        let delegated_len = self.prefix_len();
        if delegated_len > 64 {
            return Err(crate::error::PlannerError::DelegationTooNarrow(
                delegated_len,
            ));
        }
        let available: u128 = 1u128 << (64 - delegated_len as u32);
        if (offset.get() as u128) >= available {
            return Err(crate::error::PlannerError::OffsetOverflow {
                offset,
                delegated_len,
                available,
            });
        }
        let network_bits = self.0.network().to_bits();
        let new_network_bits = network_bits | ((offset.get() as u128) << 64);
        let net = Ipv6Net::new(Ipv6Addr::from_bits(new_network_bits), 64)
            .expect("prefix len 64 is always valid");
        Ok(DownstreamPrefix(net))
    }
}

impl fmt::Display for DelegatedPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// A /64 carved out of a [`DelegatedPrefix`] and assigned to exactly one
/// downstream interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DownstreamPrefix(Ipv6Net);

impl DownstreamPrefix {
    pub fn new(net: Ipv6Net) -> Result<Self, TypeError> {
        if net.prefix_len() != 64 {
            return Err(TypeError::NotASlash64(net));
        }
        Ok(Self(net))
    }

    pub fn net(&self) -> Ipv6Net {
        self.0
    }

    /// The switch's own address within this /64, per the configured host
    /// offset.
    pub fn host_address(&self, host_offset: HostOffset) -> Ipv6Addr {
        let network_bits = self.0.network().to_bits();
        Ipv6Addr::from_bits(network_bits | (host_offset.get() as u128))
    }
}

impl fmt::Display for DownstreamPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// A DHCP Unique Identifier (DUID), generated once and persisted for the
/// lifetime of the installation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Duid(Vec<u8>);

/// RFC 8415 §11.2's DUID-LLT epoch: midnight (UTC), January 1, 2000.
const DUID_TIME_EPOCH_UNIX_SECS: u64 = 946_684_800;

impl Duid {
    const TYPE_LLT: u16 = 1;
    const TYPE_LL: u16 = 3;
    const HTYPE_ETHERNET: u16 = 1;

    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// A DUID-LLT (link-layer address plus time) from the upstream
    /// interface's MAC address, per design brief §8. Generate once and
    /// persist (§11) — regenerating would look like a new client to the
    /// server.
    ///
    /// The DUID-LL/LLT bytes are built by hand (RFC 8415 §11.3/§11.4)
    /// rather than via `dhcproto`'s `Duid::link_layer*`, whose signature
    /// takes the link-layer address as a 16-byte `Ipv6Addr` and always
    /// writes all 16 bytes — not the exactly-6-byte field Ethernet
    /// requires.
    pub fn llt(mac: MacAddress, now: std::time::SystemTime) -> Self {
        let secs_since_2000 = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(DUID_TIME_EPOCH_UNIX_SECS);
        let time_field = (secs_since_2000 % (u32::MAX as u64)) as u32;

        let mac = mac.octets();
        let mut bytes = Vec::with_capacity(8 + mac.len());
        bytes.extend_from_slice(&Self::TYPE_LLT.to_be_bytes());
        bytes.extend_from_slice(&Self::HTYPE_ETHERNET.to_be_bytes());
        bytes.extend_from_slice(&time_field.to_be_bytes());
        bytes.extend_from_slice(&mac);
        Self(bytes)
    }

    /// A DUID-LL (link-layer address only, no time) — the fallback noted
    /// in design brief §8 if a stable time source isn't available at
    /// first boot.
    pub fn ll(mac: MacAddress) -> Self {
        let mac = mac.octets();
        let mut bytes = Vec::with_capacity(4 + mac.len());
        bytes.extend_from_slice(&Self::TYPE_LL.to_be_bytes());
        bytes.extend_from_slice(&Self::HTYPE_ETHERNET.to_be_bytes());
        bytes.extend_from_slice(&mac);
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// An Identity Association ID for the IA_PD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Iaid(u32);

impl Iaid {
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// A DHCPv6/RA lifetime in seconds, where `0xffff_ffff` means "infinite"
/// (RFC 8415 §7.7). Kept as its own representation so callers can't
/// accidentally treat the sentinel as a 136-year duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifetimeSeconds {
    Finite(u32),
    Infinite,
}

impl LifetimeSeconds {
    const INFINITE_RAW: u32 = 0xffff_ffff;

    pub fn from_raw(raw: u32) -> Self {
        if raw == Self::INFINITE_RAW {
            Self::Infinite
        } else {
            Self::Finite(raw)
        }
    }

    pub fn as_raw(self) -> u32 {
        match self {
            Self::Finite(v) => v,
            Self::Infinite => Self::INFINITE_RAW,
        }
    }

    pub fn as_duration(self) -> Option<Duration> {
        match self {
            Self::Finite(v) => Some(Duration::from_secs(v as u64)),
            Self::Infinite => None,
        }
    }
}

impl fmt::Display for LifetimeSeconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finite(secs) => write!(f, "{secs}s"),
            Self::Infinite => f.write_str("infinite"),
        }
    }
}

/// The preferred lifetime of a delegated prefix or advertised RA prefix —
/// distinct from [`ValidLifetime`] so the two can never be swapped by
/// argument-order mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreferredLifetime(pub LifetimeSeconds);

impl fmt::Display for PreferredLifetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// The valid lifetime of a delegated prefix or advertised RA prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidLifetime(pub LifetimeSeconds);

impl fmt::Display for ValidLifetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(s: &str) -> Ipv6Net {
        s.parse().unwrap()
    }

    #[test]
    fn kernel_name_maps_eos_names_to_netdev_names() {
        // Every expectation here was read off a real EOS 4.33.0F switch's
        // /sys/class/net.
        for (eos, kernel) in [
            ("Ethernet1", "et1"),
            ("Ethernet49/1", "et49_1"),
            ("Vlan100", "vlan100"),
            ("Vlan3999", "vlan3999"),
            ("Loopback994", "lo994"),
            ("Port-Channel999", "po999"),
            ("Management1", "ma1"),
        ] {
            assert_eq!(
                InterfaceName::new(eos).unwrap().kernel_name().as_str(),
                kernel,
                "for {eos}"
            );
        }
    }

    #[test]
    fn kernel_name_accepts_short_forms_and_raw_kernel_names() {
        // EOS short forms lowercase straight into the kernel convention,
        // and an already-kernel-style name passes through unchanged.
        for (input, kernel) in [
            ("Et49/1", "et49_1"),
            ("Po999", "po999"),
            ("et1", "et1"),
            ("vlan100", "vlan100"),
        ] {
            assert_eq!(
                InterfaceName::new(input).unwrap().kernel_name().as_str(),
                kernel,
                "for {input}"
            );
        }
    }

    #[test]
    fn mac_address_parses_sysfs_form_and_rejects_malformed() {
        let mac: MacAddress = "00:1c:73:aa:bb:cc".parse().unwrap();
        assert_eq!(mac.octets(), [0x00, 0x1c, 0x73, 0xaa, 0xbb, 0xcc]);
        assert_eq!(mac.to_string(), "00:1c:73:aa:bb:cc");

        assert!("not-a-mac".parse::<MacAddress>().is_err());
        assert!("00:1c:73:aa:bb".parse::<MacAddress>().is_err());
        assert!("00:1c:73:aa:bb:zz".parse::<MacAddress>().is_err());
    }

    #[test]
    fn duid_llt_encodes_type_htype_time_and_mac() {
        let mac = MacAddress::new([0x00, 0x1c, 0x73, 0xaa, 0xbb, 0xcc]);
        let now =
            std::time::UNIX_EPOCH + Duration::from_secs(super::DUID_TIME_EPOCH_UNIX_SECS + 100);
        let duid = Duid::llt(mac, now);
        let bytes = duid.as_bytes();
        assert_eq!(bytes.len(), 14);
        assert_eq!(&bytes[0..2], &1u16.to_be_bytes()); // DUID-LLT
        assert_eq!(&bytes[2..4], &1u16.to_be_bytes()); // Ethernet
        assert_eq!(&bytes[4..8], &100u32.to_be_bytes());
        assert_eq!(&bytes[8..14], &mac.octets());
    }

    #[test]
    fn duid_ll_encodes_type_htype_and_mac() {
        let mac = MacAddress::new([1, 2, 3, 4, 5, 6]);
        let duid = Duid::ll(mac);
        let bytes = duid.as_bytes();
        assert_eq!(bytes.len(), 10);
        assert_eq!(&bytes[0..2], &3u16.to_be_bytes()); // DUID-LL
        assert_eq!(&bytes[2..4], &1u16.to_be_bytes()); // Ethernet
        assert_eq!(&bytes[4..10], &mac.octets());
    }

    #[test]
    fn downstream_prefix_offset_selects_nth_slash64() {
        let delegated = DelegatedPrefix::new(net("2001:db8:abcd::/56"));
        for (offset, expected) in [
            (0, "2001:db8:abcd::/64"),
            (1, "2001:db8:abcd:1::/64"),
            (255, "2001:db8:abcd:ff::/64"),
        ] {
            let d = delegated
                .downstream_prefix(PrefixOffset::new(offset))
                .unwrap();
            assert_eq!(d.net(), net(expected), "offset {offset}");
        }
    }

    #[test]
    fn downstream_prefix_offset_overflow_rejected() {
        let delegated = DelegatedPrefix::new(net("2001:db8:abcd::/56"));
        // /56 delegation has 2^(64-56) = 256 offsets: 0..=255.
        let err = delegated
            .downstream_prefix(PrefixOffset::new(256))
            .unwrap_err();
        assert!(matches!(
            err,
            crate::error::PlannerError::OffsetOverflow { available: 256, .. }
        ));
    }

    #[test]
    fn host_address_uses_configured_offset() {
        let d = DownstreamPrefix::new(net("2001:db8:abcd:1::/64")).unwrap();
        assert_eq!(
            d.host_address(HostOffset::new(1)),
            "2001:db8:abcd:1::1".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(
            d.host_address(HostOffset::new(0xbeef)),
            "2001:db8:abcd:1::beef".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn downstream_prefix_rejects_non_slash64() {
        let err = DownstreamPrefix::new(net("2001:db8:abcd::/56")).unwrap_err();
        assert!(matches!(err, TypeError::NotASlash64(_)));
    }

    #[test]
    fn lifetime_seconds_infinite_sentinel() {
        assert_eq!(
            LifetimeSeconds::from_raw(0xffff_ffff),
            LifetimeSeconds::Infinite
        );
        assert_eq!(LifetimeSeconds::Infinite.as_duration(), None);
        assert_eq!(
            LifetimeSeconds::from_raw(3600).as_duration(),
            Some(Duration::from_secs(3600))
        );
    }
}

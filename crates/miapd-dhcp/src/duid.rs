//! DUID generation (design brief §8: "DUID-LLT or DUID-LL from the
//! upstream interface MAC").
//!
//! We build the DUID-LL bytes by hand (RFC 8415 §11.4) rather than using
//! `dhcproto::v6::duid::Duid::link_layer`, whose signature takes the
//! link-layer address as a 16-byte `Ipv6Addr` and always writes all 16
//! bytes — correct for a DUID type that literally stored an IPv6 address,
//! but not for DUID-LL/DUID-LLT, whose link-layer-address field is exactly
//! as long as the hardware type requires (6 bytes for Ethernet).

use miapd_core::types::Duid;
use std::time::{SystemTime, UNIX_EPOCH};

const DUID_TYPE_LLT: u16 = 1;
const DUID_TYPE_LL: u16 = 3;
const HTYPE_ETHERNET: u16 = 1;

/// RFC 8415 §11.2's DUID-LLT epoch: midnight (UTC), January 1, 2000.
const DUID_TIME_EPOCH_UNIX_SECS: u64 = 946_684_800;

/// Generate a DUID-LLT (link-layer address plus time) from the upstream
/// interface's MAC address, per design brief §8. Should be generated once
/// and persisted (§11) — regenerating it would look like a new client to
/// the server.
pub fn generate_llt(mac: [u8; 6], now: SystemTime) -> Duid {
    let secs_since_2000 = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(DUID_TIME_EPOCH_UNIX_SECS);
    let time_field = (secs_since_2000 % (u32::MAX as u64)) as u32;

    let mut bytes = Vec::with_capacity(8 + mac.len());
    bytes.extend_from_slice(&DUID_TYPE_LLT.to_be_bytes());
    bytes.extend_from_slice(&HTYPE_ETHERNET.to_be_bytes());
    bytes.extend_from_slice(&time_field.to_be_bytes());
    bytes.extend_from_slice(&mac);
    Duid::new(bytes)
}

/// Generate a DUID-LL (link-layer address only, no time) — the fallback
/// noted in §8 if a stable time source isn't available at first boot.
pub fn generate_ll(mac: [u8; 6]) -> Duid {
    let mut bytes = Vec::with_capacity(4 + mac.len());
    bytes.extend_from_slice(&DUID_TYPE_LL.to_be_bytes());
    bytes.extend_from_slice(&HTYPE_ETHERNET.to_be_bytes());
    bytes.extend_from_slice(&mac);
    Duid::new(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llt_encodes_type_htype_time_and_mac() {
        let mac = [0x00, 0x1c, 0x73, 0xaa, 0xbb, 0xcc];
        let now = UNIX_EPOCH + std::time::Duration::from_secs(DUID_TIME_EPOCH_UNIX_SECS + 100);
        let duid = generate_llt(mac, now);
        let bytes = duid.as_bytes();
        assert_eq!(bytes.len(), 14);
        assert_eq!(&bytes[0..2], &DUID_TYPE_LLT.to_be_bytes());
        assert_eq!(&bytes[2..4], &HTYPE_ETHERNET.to_be_bytes());
        assert_eq!(&bytes[4..8], &100u32.to_be_bytes());
        assert_eq!(&bytes[8..14], &mac);
    }

    #[test]
    fn ll_encodes_type_htype_and_mac() {
        let mac = [1, 2, 3, 4, 5, 6];
        let duid = generate_ll(mac);
        let bytes = duid.as_bytes();
        assert_eq!(bytes.len(), 10);
        assert_eq!(&bytes[0..2], &DUID_TYPE_LL.to_be_bytes());
        assert_eq!(&bytes[2..4], &HTYPE_ETHERNET.to_be_bytes());
        assert_eq!(&bytes[4..10], &mac);
    }
}

//! Reading an interface's MAC address, for DUID-LLT generation (design
//! brief §8). Plain Linux sysfs — no EOS SDK needed, so this works both
//! on-switch and in local/off-switch testing against a real interface.

use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MacAddressError {
    #[error("reading {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("malformed MAC address {0:?}")]
    Malformed(String),
}

/// `kernel_name` must be the Linux netdev name (`et49_1`, `vlan100`, ...)
/// — see `InterfaceName::kernel_name` — not the EOS CLI name.
pub fn read_mac_address(kernel_name: &str) -> Result<[u8; 6], MacAddressError> {
    let path = Path::new("/sys/class/net")
        .join(kernel_name)
        .join("address");
    let text = std::fs::read_to_string(&path).map_err(|source| MacAddressError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_mac_address(text.trim())
}

pub fn parse_mac_address(text: &str) -> Result<[u8; 6], MacAddressError> {
    let mut bytes = [0u8; 6];
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 6 {
        return Err(MacAddressError::Malformed(text.to_string()));
    }
    for (i, part) in parts.iter().enumerate() {
        bytes[i] = u8::from_str_radix(part, 16)
            .map_err(|_| MacAddressError::Malformed(text.to_string()))?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_well_formed_mac() {
        assert_eq!(
            parse_mac_address("00:1c:73:aa:bb:cc").unwrap(),
            [0x00, 0x1c, 0x73, 0xaa, 0xbb, 0xcc]
        );
    }

    #[test]
    fn rejects_malformed_mac() {
        assert!(parse_mac_address("not-a-mac").is_err());
        assert!(parse_mac_address("00:1c:73:aa:bb").is_err());
    }
}

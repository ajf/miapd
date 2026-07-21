//! Reading an interface's MAC address, for DUID-LLT generation (design
//! brief §8). Plain Linux sysfs — no EOS SDK needed, so this works both
//! on-switch and in local/off-switch testing against a real interface.
//!
//! One sanctioned freestanding function: pure I/O glue at the binary's
//! edge, belonging to no type (parsing lives on
//! [`MacAddress`]`::from_str` in `miapd-core`).

use miapd_core::error::TypeError;
use miapd_core::types::{KernelInterfaceName, MacAddress};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MacAddressError {
    #[error("reading {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error(transparent)]
    Malformed(#[from] TypeError),
}

pub fn read_mac_address(kernel_name: &KernelInterfaceName) -> Result<MacAddress, MacAddressError> {
    let path = Path::new("/sys/class/net")
        .join(kernel_name.as_str())
        .join("address");
    let text = std::fs::read_to_string(&path).map_err(|source| MacAddressError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(text.trim().parse::<MacAddress>()?)
}

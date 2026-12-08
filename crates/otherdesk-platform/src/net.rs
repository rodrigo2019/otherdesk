//! This computer's network adapters, for waking it up from another one.

/// The hardware (MAC) addresses of this computer's wired and wireless
/// network adapters: a Wake-on-LAN packet with one of them wakes it.
pub fn mac_addresses() -> Vec<[u8; 6]> {
    #[cfg(windows)]
    return crate::win32::net::mac_addresses();
    #[cfg(not(windows))]
    Vec::new()
}

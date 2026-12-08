//! Network adapters' hardware addresses, from `GetAdaptersAddresses`.

#![allow(unsafe_code)]

use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST,
    GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;

/// Ethernet, and Wi-Fi (which few computers wake on, but some do).
const ETHERNET: u32 = 6;
const WIFI: u32 = 71;

pub(crate) fn mac_addresses() -> Vec<[u8; 6]> {
    let flags = GAA_FLAG_SKIP_UNICAST | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..3 {
        // u64s, for the alignment the structures need.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: a buffer of `size` bytes; Windows says how much more it
        // needs when that isn't enough.
        let error = unsafe { GetAdaptersAddresses(u32::from(AF_UNSPEC.0), flags, None, Some(first), &mut size) };
        // ERROR_BUFFER_OVERFLOW
        if error == 111 {
            continue;
        }
        if error != 0 {
            return Vec::new();
        }
        let mut macs = Vec::new();
        let mut at = first.cast_const();
        // SAFETY: a list Windows wrote into `buf`, alive throughout.
        while let Some(adapter) = unsafe { at.as_ref() } {
            let mac: [u8; 6] = adapter.PhysicalAddress[..6].try_into().expect("6 of 8");
            if (adapter.IfType == ETHERNET || adapter.IfType == WIFI)
                && adapter.PhysicalAddressLength == 6
                && mac != [0; 6]
                && !macs.contains(&mac)
            {
                macs.push(mac);
            }
            at = adapter.Next;
        }
        return macs;
    }
    Vec::new()
}

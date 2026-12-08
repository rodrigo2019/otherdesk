//! Wake-on-LAN: a "magic packet" (six 0xFF bytes, then the computer's
//! hardware address sixteen times) broadcast on the local network wakes a
//! computer that is asleep or off, if its network adapter and firmware are
//! set to.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;

use crate::store::PairedStore;

/// The ports Wake-on-LAN packets usually go to: discard and echo.
const PORTS: [u16; 2] = [9, 7];

pub(crate) fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xFF; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        *chunk = mac;
    }
    packet
}

/// Sends a magic packet for each of `macs` every way that may reach the
/// computer: broadcast from each of this computer's networks, to each
/// network's own broadcast address, and straight to where it was last
/// (`last`). How many were sent.
pub(crate) fn send(macs: &[[u8; 6]], last: &[SocketAddr]) -> std::io::Result<usize> {
    let mut targets: Vec<SocketAddr> = Vec::new();
    let mut from: Vec<Ipv4Addr> = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = &iface.addr
            && !iface.is_loopback()
            && iface.is_oper_up()
        {
            from.push(v4.ip);
            if let Some(broadcast) = v4.broadcast {
                targets.extend(PORTS.map(|p| SocketAddr::new(IpAddr::V4(broadcast), p)));
            }
        }
    }
    targets.extend(PORTS.map(|p| SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), p)));
    // Still in the router's memory a while after it went to sleep.
    targets.extend(last.iter().filter(|a| a.is_ipv4()).map(|a| SocketAddr::new(a.ip(), PORTS[0])));
    targets.dedup();

    let mut sockets = Vec::new();
    // One from each network: a broadcast from the unbound socket leaves by
    // one of them only.
    for ip in from {
        if let Ok(s) = UdpSocket::bind((ip, 0)) {
            sockets.push(s);
        }
    }
    sockets.push(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?);
    let mut sent = 0;
    let mut last_error = None;
    for socket in &sockets {
        let _ = socket.set_broadcast(true);
        for mac in macs {
            let packet = magic_packet(*mac);
            for target in &targets {
                match socket.send_to(&packet, target) {
                    Ok(_) => sent += 1,
                    Err(e) => last_error = Some(e),
                }
            }
        }
    }
    match (sent, last_error) {
        (0, Some(e)) => Err(e),
        _ => Ok(sent),
    }
}

/// Whether this computer is on the network a computer was last on, where
/// it listened at `last`: one of this computer's IPv4 networks holds one
/// of them. Its packets can't wake it from anywhere else: broadcasts stay
/// on their network, and routers don't let them in. With nowhere known, it
/// may be.
pub(crate) fn on_its_network(last: &[SocketAddr]) -> bool {
    among(last, &networks())
}

/// This computer's IPv4 networks: (address, mask).
pub(crate) fn networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|iface| iface.is_oper_up())
        .filter_map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect()
}

/// [`on_its_network`], with this computer's networks.
pub(crate) fn among(last: &[SocketAddr], mine: &[(Ipv4Addr, Ipv4Addr)]) -> bool {
    let theirs: Vec<Ipv4Addr> = last
        .iter()
        .filter_map(|a| match a.ip().to_canonical() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    if theirs.is_empty() {
        return true;
    }
    theirs.iter().any(|&t| t.is_loopback() || mine.iter().any(|&(ip, mask)| same_network(ip, mask, t)))
}

fn same_network(ip: Ipv4Addr, mask: Ipv4Addr, other: Ipv4Addr) -> bool {
    let mask = u32::from(mask);
    mask != 0 && u32::from(ip) & mask == u32::from(other) & mask
}

/// A paired computer [`wake_paired`] sent packets to.
pub struct Woken {
    pub name: String,
    /// This computer is on its network: the packets can reach it.
    pub on_its_network: bool,
}

/// Wakes a computer paired with the Otherdesk whose folder is `home`,
/// named `which` (or whose name or ID starts so), without starting
/// Otherdesk.
pub fn wake_paired(home: &Path, which: &str) -> crate::Result<Woken> {
    let paired = PairedStore::load(home)?;
    let want = which.to_lowercase();
    let all: Vec<_> = paired.iter().collect();
    let exact: Vec<_> = all.iter().filter(|(_, p)| p.name.to_lowercase() == want).collect();
    let starting: Vec<_> = all
        .iter()
        .filter(|(id, p)| p.name.to_lowercase().starts_with(&want) || id.to_hex().starts_with(&want))
        .collect();
    let (_, computer) = match (exact.as_slice(), starting.as_slice()) {
        ([one], _) | ([], [one]) => **one,
        _ => return Err(crate::Error::NotFound),
    };
    if computer.macs.is_empty() {
        return Err(crate::Error::CantWake);
    }
    send(&computer.macs, &computer.addrs)?;
    Ok(Woken { name: computer.name.clone(), on_its_network: on_its_network(&computer.addrs) })
}

/// `aa:bb:cc:dd:ee:ff`.
pub fn format_mac(mac: [u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_magic_packet_is_six_ffs_then_the_address_sixteen_times() {
        let mac = [0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e];
        let packet = magic_packet(mac);
        assert_eq!(packet[..6], [0xFF; 6]);
        for i in 0..16 {
            assert_eq!(packet[6 + i * 6..12 + i * 6], mac);
        }
        assert_eq!(format_mac(mac), "00:1a:2b:3c:4d:5e");
    }

    #[test]
    fn computers_are_on_the_network_whose_addresses_they_share() {
        let home = Ipv4Addr::new(192, 168, 100, 20);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        assert!(same_network(home, mask, Ipv4Addr::new(192, 168, 100, 31)));
        assert!(!same_network(home, mask, Ipv4Addr::new(192, 168, 1, 31)));
        assert!(!same_network(home, mask, Ipv4Addr::new(10, 0, 0, 5)));
        assert!(same_network(Ipv4Addr::new(10, 1, 2, 3), Ipv4Addr::new(255, 0, 0, 0), Ipv4Addr::new(10, 200, 0, 1)));
        // A mask of nothing (a tunnel, say) holds no one.
        assert!(!same_network(home, Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(8, 8, 8, 8)));

        // Somewhere never seen is no network of this computer's.
        assert!(!on_its_network(&["203.0.113.9:47480".parse().unwrap()]));
        // Nowhere known: it may be anywhere.
        assert!(on_its_network(&[]));
        assert!(on_its_network(&["127.0.0.1:47480".parse().unwrap()]));
    }

    #[test]
    fn packets_reach_a_listener_where_the_computer_was() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let port = listener.local_addr().unwrap().port();
        // `send` aims at port 9 of the last address; aim one straight at
        // the listener to check the packet itself.
        let mac = [1, 2, 3, 4, 5, 6];
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.send_to(&magic_packet(mac), ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 200];
        let (n, _) = listener.recv_from(&mut buf).unwrap();
        assert_eq!(buf[..n], magic_packet(mac));
        assert!(send(&[mac], &["127.0.0.1:47480".parse().unwrap()]).unwrap() > 0);
    }
}

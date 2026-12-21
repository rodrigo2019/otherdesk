//! Finding other computers running Otherdesk on the local network, with
//! multicast DNS (the way printers and Chromecasts show up on their own).

use std::net::{IpAddr, SocketAddr};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use otherdesk_proto::PROTOCOL_VERSION;

use crate::Result;
use crate::identity::{DeviceId, Identity};

const SERVICE_TYPE: &str = "_otherdesk._tcp.local.";

pub(crate) enum Found {
    /// A computer announced itself, or changed its addresses. `protocol`
    /// is the version of the protocol it speaks, if it said.
    Up { id: DeviceId, name: String, addrs: Vec<SocketAddr>, fullname: String, protocol: Option<u16> },
    /// The announcement with this full name went away.
    Down { fullname: String },
}

/// Advertises this computer and reports others until dropped.
pub(crate) struct Discovery {
    daemon: ServiceDaemon,
}

impl Discovery {
    pub fn start(me: &Identity, port: u16, mut on_found: impl FnMut(Found) + Send + 'static) -> Result<Self> {
        // Stopped again if a step below fails.
        let discovery = Discovery { daemon: ServiceDaemon::new()? };
        let daemon = &discovery.daemon;
        let id_hex = me.id.to_hex();
        // Instance names must be unique on the network; the name alone isn't.
        let instance = format!("{} {}", me.name, &id_hex[..8]);
        let host = format!("otherdesk-{}.local.", &id_hex[..16]);
        let props = [("id", id_hex.clone()), ("name", me.name.clone()), ("v", PROTOCOL_VERSION.to_string())];
        let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", port, &props[..])?.enable_addr_auto();
        daemon.register(info)?;

        let events = daemon.browse(SERVICE_TYPE)?;
        let my_id = me.id;
        std::thread::Builder::new().name("otherdesk-discovery".into()).spawn(move || {
            while let Ok(event) = events.recv() {
                match event {
                    ServiceEvent::ServiceResolved(svc) => {
                        let Some(id) = svc.get_property_val_str("id").and_then(DeviceId::from_hex) else {
                            continue;
                        };
                        // Computers on other versions too: a paired one
                        // can be asked to update.
                        let protocol = svc.get_property_val_str("v").and_then(|v| v.parse().ok());
                        if id == my_id {
                            continue;
                        }
                        let name = svc.get_property_val_str("name").unwrap_or("Unnamed computer").to_owned();
                        let mut addrs: Vec<SocketAddr> = svc
                            .addresses
                            .iter()
                            .map(|a| SocketAddr::new(a.to_ip_addr(), svc.port))
                            .filter(|a| !is_link_local(a.ip()) && !a.ip().is_loopback())
                            .collect();
                        // Try addresses on one of our own subnets first, then
                        // other IPv4 (what home networks route reliably), then IPv6.
                        let ours = local_addresses();
                        addrs.sort_by_key(|a| (!same_subnet(a.ip(), &ours), a.is_ipv6(), *a));
                        on_found(Found::Up { id, name, addrs, fullname: svc.fullname.clone(), protocol });
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => on_found(Found::Down { fullname }),
                    _ => {}
                }
            }
        })?;
        Ok(discovery)
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Whether `ip` shares a /24 with one of our IPv4 addresses: a cheap guess at
/// "on the same home network" without asking the OS for netmasks.
fn same_subnet(ip: IpAddr, ours: &[IpAddr]) -> bool {
    let IpAddr::V4(v4) = ip else { return false };
    ours.iter().any(|o| matches!(o, IpAddr::V4(o4) if o4.octets()[..3] == v4.octets()[..3]))
}

/// This computer's addresses on its networks, for showing in settings.
pub fn local_addresses() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback() && !i.is_link_local())
        .map(|i| i.ip())
        .collect();
    ips.sort_by_key(|ip| (ip.is_ipv6(), *ip));
    ips.dedup();
    ips
}

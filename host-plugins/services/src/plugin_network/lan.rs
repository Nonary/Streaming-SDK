//! Host-side TCP admission. Evaluate the live destination interface on each
//! connection, including when the listener was bound to 0.0.0.0.
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, TcpStream};

#[derive(Clone, Default)]
pub(super) struct ListenerPeers {
    pub remote_ipv4: bool,
    pub exact: BTreeSet<IpAddr>,
    pub lan: Option<Lan>,
}

#[derive(Clone)]
pub(super) struct Lan {
    pub scope: Scope,
    pub netmask: std::sync::Arc<dyn Fn(Ipv4Addr) -> Option<Ipv4Addr> + Send + Sync>,
}

#[derive(Clone)]
pub(super) enum Scope {
    Any,
    ClientNetworks(Vec<Ipv4Addr>),
}

impl ListenerPeers {
    pub fn admits(&self, socket: &TcpStream, peer: IpAddr) -> bool {
        if (self.remote_ipv4 && peer.is_ipv4()) || self.exact.contains(&peer.to_canonical()) {
            return true;
        }
        let (Some(lan), IpAddr::V4(remote)) = (&self.lan, peer) else {
            return false;
        };
        let Ok(IpAddr::V4(local)) = socket.local_addr().map(|addr| addr.ip()) else {
            return false;
        };
        if !local.is_private() || !remote.is_private() {
            return false;
        }
        (lan.netmask)(local).is_some_and(|mask| lan.scope.contains(local, mask, remote))
    }
}

impl Scope {
    pub fn new(clients: Option<&[IpAddr]>) -> Self {
        match clients {
            None => Self::Any,
            Some(peers) => Self::ClientNetworks(
                peers
                    .iter()
                    .filter_map(|peer| match peer {
                        IpAddr::V4(ip) if ip.is_private() => Some(*ip),
                        _ => None,
                    })
                    .collect(),
            ),
        }
    }

    fn contains(&self, local: Ipv4Addr, mask: Ipv4Addr, remote: Ipv4Addr) -> bool {
        let mask = u32::from(mask);
        let hosts = !mask;
        // Missing, non-contiguous, host-only and point-to-point masks
        // cannot identify a LAN. Never widen a network past its private block.
        if mask == 0 || hosts < 3 || !hosts.wrapping_add(1).is_power_of_two() {
            return false;
        }
        let first = u32::from(local) & mask;
        let last = first | hosts;
        let member = |ip: Ipv4Addr| (first + 1..last).contains(&u32::from(ip));
        Ipv4Addr::from(first).is_private()
            && Ipv4Addr::from(last).is_private()
            && member(local)
            && member(remote)
            && match self {
                Self::Any => true,
                Self::ClientNetworks(clients) => clients.iter().copied().any(member),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_uses_the_interface_mask_and_selected_client_networks() {
        let host = Ipv4Addr::new(192, 168, 4, 3);
        let mask = Ipv4Addr::new(255, 255, 254, 0);
        let phone = Ipv4Addr::new(192, 168, 5, 200);
        let selected = Scope::new(Some(&[Ipv4Addr::new(192, 168, 4, 8).into()]));
        assert!(selected.contains(host, mask, phone));
        assert!(!selected.contains(host, Ipv4Addr::new(255, 255, 255, 0), phone));
        assert!(!Scope::new(Some(&[])).contains(host, mask, phone));
        assert!(
            !Scope::new(Some(&[Ipv4Addr::new(10, 1, 2, 3).into()])).contains(host, mask, phone)
        );
        for ip in [
            "192.168.4.0",
            "192.168.5.255",
            "192.168.6.1",
            "10.0.0.1",
            "203.0.113.1",
        ] {
            assert!(!Scope::Any.contains(host, mask, ip.parse().unwrap()));
        }
        for invalid in [
            "0.0.0.0",
            "255.0.254.0",
            "255.0.0.0",
            "255.255.255.254",
            "255.255.255.255",
        ] {
            assert!(!Scope::Any.contains(host, invalid.parse().unwrap(), phone));
        }
    }
}

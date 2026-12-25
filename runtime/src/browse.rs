//! Resolve a provider's DNS-SD hint without requiring a UI toolkit.
use crate::{Candidate, Client, Discovery, Result, hosts::valid_text};
use mdns_sd::{RecvTimeoutError, ServiceDaemon, ServiceEvent};
use std::{
    net::SocketAddrV4,
    time::{Duration, Instant},
};

impl Client {
    /// Return up to 64 unverified host suggestions. Explicit provider lists
    /// return immediately. A DNS-SD hint triggers a blocking IPv4 browse for
    /// at most five seconds, or less if requested. Zero skips multicast.
    /// Use [Self::discover] to integrate your own event-driven browser.
    pub fn browse(&self, timeout: Duration) -> Result<Vec<Candidate>> {
        match self.discover()? {
            Discovery::Hosts(hosts) => Ok(hosts),
            Discovery::Service(_) if timeout.is_zero() => Ok(Vec::new()),
            Discovery::Service(service) => {
                let deadline = Instant::now() + timeout.min(Duration::from_secs(5));
                let daemon = ServiceDaemon::new()?;
                let result = match daemon.browse(&service) {
                    Ok(events) => collect(&service, deadline, || events.recv_deadline(deadline)),
                    Err(error) => Err(error.into()),
                };
                // Dropping the handle alone does not stop the daemon. Enqueue
                // shutdown even if starting or receiving the browse failed.
                daemon.shutdown()?;
                result
            }
        }
    }
}

fn instance(fullname: &str, service: &str) -> Option<String> {
    let (prefix, suffix) = fullname.split_at_checked(fullname.len().checked_sub(service.len())?)?;
    let name = prefix.strip_suffix('.')?;
    if !suffix.eq_ignore_ascii_case(service) || !valid_text(name) {
        return None;
    }
    Some(name.replace("\\.", ".").replace("\\\\", "\\"))
}

fn collect(
    service: &str,
    deadline: Instant,
    mut next: impl FnMut() -> std::result::Result<ServiceEvent, RecvTimeoutError>,
) -> Result<Vec<Candidate>> {
    const MAX_RECORDS: usize = 64;
    let mut found = Vec::<(SocketAddrV4, String)>::new();
    // A populated event queue can keep yielding records past recv_deadline.
    while Instant::now() < deadline && found.len() < MAX_RECORDS {
        match next() {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let Some(name) = instance(info.get_fullname(), service) else {
                    continue;
                };
                found.retain(|(_, old)| !old.eq_ignore_ascii_case(&name));
                if !info.is_valid() || info.get_port() == 0 {
                    continue;
                }
                for ip in info.get_addresses_v4() {
                    if ip.is_unspecified()
                        || ip.is_loopback()
                        || ip.is_multicast()
                        || ip.is_broadcast()
                    {
                        continue;
                    }
                    found.push((SocketAddrV4::new(ip, info.get_port()), name.clone()));
                    if found.len() == MAX_RECORDS {
                        break;
                    }
                }
            }
            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                if let Some(name) = instance(&fullname, service) {
                    found.retain(|(_, old)| !old.eq_ignore_ascii_case(&name));
                }
            }
            Ok(ServiceEvent::SearchStopped(_)) | Err(RecvTimeoutError::Timeout) => break,
            Err(e) => return Err(e.into()),
            _ => {}
        }
    }
    // Keep aliases until the end so one goodbye cannot hide another live instance.
    found.sort_by_key(|(address, _)| *address);
    found.dedup_by_key(|(address, _)| *address);
    Ok(found
        .into_iter()
        .map(|(address, name)| Candidate {
            address: address.to_string(),
            name,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdns_sd::ServiceInfo;
    const SERVICE: &str = "_nvstream._tcp.local.";

    fn resolved(name: &str, ips: &str, port: u16) -> ServiceEvent {
        let info = ServiceInfo::new(SERVICE, name, "pc.local.", ips, port, None).unwrap();
        ServiceEvent::ServiceResolved(Box::new(info.as_resolved_service()))
    }

    fn browse(events: impl IntoIterator<Item = ServiceEvent>) -> Vec<Candidate> {
        let mut events = events.into_iter();
        collect(SERVICE, Instant::now() + Duration::from_secs(5), || {
            events.next().ok_or(RecvTimeoutError::Timeout)
        })
        .unwrap()
    }

    #[test]
    fn accepts_only_valid_unicast_ipv4_and_keeps_distinct_ports() {
        let hosts = browse([
            resolved(
                "ignored",
                "0.0.0.0,127.0.0.1,224.1.1.1,255.255.255.255,::1",
                1,
            ),
            resolved("no-port", "192.0.2.1", 0),
            resolved("bad\nname", "192.0.2.2", 1),
            resolved("Living.Room", "192.0.2.3,2001:db8::1", 47989),
            resolved("another copy", "192.0.2.3", 47989),
            resolved("Other", "192.0.2.3", 48989),
        ]);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "Living.Room");
        assert_eq!(hosts[0].address, "192.0.2.3:47989");
        assert_eq!(hosts[1].address, "192.0.2.3:48989");
    }

    #[test]
    fn refresh_and_goodbye_discard_stale_endpoints() {
        let hosts = browse([
            resolved("New", "192.0.2.1", 1),
            resolved("Old", "192.0.2.2,192.0.2.3", 2),
            resolved("New", "192.0.2.2", 2),
            ServiceEvent::ServiceRemoved(SERVICE.into(), format!("old.{SERVICE}")),
        ]);
        assert_eq!(
            hosts,
            [Candidate {
                name: "New".into(),
                address: "192.0.2.2:2".into()
            }]
        );
    }

    #[test]
    fn bounded_even_with_queued_events_and_propagates_channel_errors() {
        let hosts = browse((1..=100).map(|i| resolved(&format!("PC {i}"), "192.0.2.1", i)));
        assert_eq!(hosts.len(), 64);
        let expired = collect(SERVICE, Instant::now(), || panic!("expired")).unwrap();
        assert!(expired.is_empty());
        assert!(
            collect(SERVICE, Instant::now() + Duration::from_secs(5), || Err(
                RecvTimeoutError::Disconnected
            ))
            .is_err()
        );
    }
}

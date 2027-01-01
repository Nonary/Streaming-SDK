//! Router leases are owned by one running group of streaming sockets.
//! Only explicit Internet access adds management. Phone approval remains LAN-only.
use igd_next::{
    Gateway, GetGenericPortMappingEntryError, PortMappingEntry, PortMappingProtocol as Protocol,
    SearchOptions, search_gateway,
};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use streaming_host_sdk::logging::Logger;

type Port = (Protocol, u16);
const LEASE: u32 = 3600;
fn ports(base: u16, forward_admin: bool) -> Vec<Port> {
    use Protocol::{TCP, UDP};
    let mut ports = vec![
        (TCP, base - 5),
        (TCP, base),
        (TCP, base + 21),
        (UDP, base + 9),
        (UDP, base + 10),
        (UDP, base + 11),
    ];
    if forward_admin {
        ports.push((TCP, base + 1));
    }
    ports
}

pub(super) struct Mappings {
    stop: Option<mpsc::Sender<()>>,
    done: mpsc::Receiver<()>,
}
impl Drop for Mappings {
    fn drop(&mut self) {
        drop(self.stop.take());
        // A slow router must not hold up listener shutdown indefinitely.
        let _ = self.done.recv_timeout(Duration::from_secs(2));
    }
}
impl Mappings {
    pub fn start(
        base: u16,
        mut forward_admin: bool,
        logger: Logger,
        policy: impl Fn() -> (bool, bool) + Send + 'static,
    ) -> Option<Self> {
        let (stop, signal) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let log = logger.clone();
        let result = thread::Builder::new()
            .name("streaming-upnp".into())
            .spawn(move || {
                let mut router = None;
                'mapping: loop {
                    let (enabled, admin) = policy();
                    if !enabled {
                        break;
                    }
                    forward_admin &= admin;
                    let result = refresh(&mut router, base, forward_admin, &signal, &log);
                    let interval = match result {
                        Ok(()) => {
                            let _ =
                                log.info(format!("UPnP streaming ports mapped for base {base}"));
                            LEASE / 2
                        }
                        Err(reason) => {
                            let _ = log.log_warning(
                                "UPnP streaming mappings incomplete",
                                &reason,
                                "Retrying in 60 seconds. Local streaming remains available.",
                            );
                            60
                        }
                    };
                    for _ in 0..interval {
                        if !matches!(
                            signal.recv_timeout(Duration::from_secs(1)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ) {
                            break 'mapping;
                        }
                        let (enabled, admin) = policy();
                        if !enabled {
                            break 'mapping;
                        }
                        if forward_admin && !admin {
                            forward_admin = false;
                            if let Some(router) = &mut router {
                                router.remove_admin(base, &log);
                            }
                        }
                    }
                }
                if let Some(router) = router {
                    router.release(&log);
                }
                let _ = finished.send(());
            });
        if let Err(error) = result {
            let _ = logger.log_warning(
                "Cannot start UPnP",
                &error.to_string(),
                "No router mappings requested.",
            );
            return None;
        }
        Some(Self {
            stop: Some(stop),
            done,
        })
    }
}

struct Router {
    gateway: Gateway,
    local: IpAddr,
    tag: String,
    owned: Vec<Port>,
}

fn inventory(gateway: &Gateway) -> Result<Vec<PortMappingEntry>, String> {
    let mut entries = Vec::new();
    let start = Instant::now();
    for index in 0..256 {
        if start.elapsed() > Duration::from_secs(8) {
            break;
        }
        match gateway.get_generic_port_mapping_entry(index) {
            Ok(entry) => entries.push(entry),
            Err(GetGenericPortMappingEntryError::SpecifiedArrayIndexInvalid) => return Ok(entries),
            Err(_) => return Err("Router did not allow checking existing mappings".into()),
        }
    }
    Err("Router mapping inventory exceeded the time or entry limit".into())
}

fn matches_owner(entry: &PortMappingEntry, local: IpAddr, tag: &str) -> bool {
    entry.internal_client.parse::<IpAddr>() == Ok(local)
        && entry.internal_port == entry.external_port
        && entry.remote_host.is_empty()
        && entry.port_mapping_description == tag
}

impl Router {
    fn discover() -> Result<Self, String> {
        let mut options = SearchOptions::default();
        options.timeout = Some(Duration::from_secs(4));
        options.single_search_timeout = Some(Duration::from_secs(2));
        let gateway = search_gateway(options)
            .map_err(|_| "No UPnP gateway found. Check the router's UPnP setting.")?;
        let route = || -> std::io::Result<IpAddr> {
            let socket = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
            socket.connect(gateway.addr)?;
            Ok(socket.local_addr()?.ip())
        };
        let local = route().map_err(|_| "Cannot determine the interface to the UPnP gateway")?;
        let tag = format!(
            "Streaming-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        Ok(Self {
            gateway,
            local,
            tag,
            owned: Vec::new(),
        })
    }
    fn remove_admin(&mut self, base: u16, log: &Logger) {
        let admin = (Protocol::TCP, base + 1);
        if self.owned.contains(&admin) {
            self.remove(&[admin], log);
        }
    }
    fn release(self, log: &Logger) {
        self.remove(&self.owned, log)
    }
    fn remove(&self, owned: &[Port], log: &Logger) {
        if owned.is_empty() {
            return;
        }
        let Ok(entries) = inventory(&self.gateway) else {
            let _ =
                log.warn("Could not verify UPnP ownership at shutdown. Check any permanent rules on the router.");
            return;
        };
        for &(proto, port) in owned {
            if entries.iter().any(|e| {
                e.protocol == proto
                    && e.external_port == port
                    && matches_owner(e, self.local, &self.tag)
            }) && self.gateway.remove_port(proto, port).is_err()
            {
                let _ = log.warn(format!(
                    "UPnP {proto:?} {port} cleanup failed. Check the router for a remaining rule."
                ));
            }
        }
    }
}

fn refresh(
    router: &mut Option<Router>,
    base: u16,
    forward_admin: bool,
    stop: &mpsc::Receiver<()>,
    log: &Logger,
) -> Result<(), String> {
    if router.is_none() {
        *router = Some(Router::discover()?);
    }
    let r = router.as_mut().unwrap();
    let entries = match inventory(&r.gateway) {
        Ok(entries) => entries,
        Err(e) => {
            // Keep the ownership tag across transient inventory failures.
            if r.owned.is_empty() {
                *router = None;
            }
            return Err(e);
        }
    };
    let mut failures = Vec::new();
    for (proto, port) in ports(base, forward_admin) {
        if !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            break;
        }
        if let Some(entry) = entries
            .iter()
            .find(|e| e.protocol == proto && e.external_port == port)
            && !matches_owner(entry, r.local, &r.tag)
        {
            if !entry.enabled
                || entry.internal_port != port
                || entry.internal_client.parse::<IpAddr>() != Ok(r.local)
                || !entry.remote_host.is_empty()
            {
                failures.push(format!("{proto:?} {port} already in use"));
            }
            continue;
        }
        let add = |lease| {
            r.gateway
                .add_port(proto, port, SocketAddr::new(r.local, port), lease, &r.tag)
        };
        let mut result = add(LEASE);
        if matches!(
            result,
            Err(igd_next::AddPortError::OnlyPermanentLeasesSupported)
        ) && port != base + 1
        {
            result = add(0);
            if result.is_ok() {
                let _ = log.info(format!("Router requires permanent UPnP mapping for {proto:?} {port}. It will be removed on orderly shutdown."));
            }
        }
        match result {
            Ok(()) => {
                if !r.owned.contains(&(proto, port)) {
                    r.owned.push((proto, port));
                }
            }
            Err(_) => failures.push(format!("Router rejected {proto:?} {port}")),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_only_actual_streaming_ports() {
        use Protocol::{TCP, UDP};
        let mut expected = ports(48989, false);
        expected.push((TCP, 48990));
        assert_eq!(ports(48989, true), expected);
        assert_eq!(
            ports(48989, false),
            [
                (TCP, 48984),
                (TCP, 48989),
                (TCP, 49010),
                (UDP, 48998),
                (UDP, 48999),
                (UDP, 49000)
            ]
        );
    }
}

#[cfg(test)]
mod gateway_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    // Exercise the real SOAP client against a loopback-only IGD. Preserve
    // an existing rule and remove only entries still bearing our tag.
    #[test]
    fn renews_and_removes_owned_entries_only() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let schema = |args: &str| args.split_whitespace().map(str::to_string).collect();
        let gateway=Gateway {addr,root_url:"/".into(),control_url:"/control".into(),control_schema_url:"/schema".into(),
            control_schema:[
            ("AddPortMapping".into(),schema("NewRemoteHost NewExternalPort NewProtocol NewInternalPort NewInternalClient NewEnabled NewPortMappingDescription NewLeaseDuration")),
            ("DeletePortMapping".into(),schema("NewRemoteHost NewExternalPort NewProtocol"))].into(),
            service_type:"urn:schemas-upnp-org:service:WANIPConnection:1".into()};
        let server = thread::spawn(move || {
            let mut added = 0;
            let mut removed = 0;
            let mut static_retry = false;
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut len = 0;
                loop {
                    let mut header = String::new();
                    assert!(stream.read_line(&mut header).unwrap() > 0);
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                stream.read_exact(&mut body).unwrap();
                let request = String::from_utf8(body).unwrap();
                let fault = |code| {
                    format!(
                        "<Fault><detail><UPnPError><errorCode>{code}</errorCode><errorDescription>fixture</errorDescription></UPnPError></detail></Fault>"
                    )
                };
                let reply = if request.contains("GetGenericPortMappingEntry") {
                    let entry = if request.contains("Index>0<") {
                        Some((47989, "manual"))
                    } else if added > 0 && request.contains("Index>1<") {
                        Some((47984, "fixture"))
                    } else {
                        None
                    };
                    match entry {
                        Some((port, name)) => format!(
                            "<GetGenericPortMappingEntryResponse><NewRemoteHost/><NewExternalPort>{port}</NewExternalPort><NewProtocol>TCP</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>127.0.0.1</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{name}</NewPortMappingDescription><NewLeaseDuration>3600</NewLeaseDuration></GetGenericPortMappingEntryResponse>"
                        ),
                        None => fault(713),
                    }
                } else if request.contains("AddPortMapping") {
                    assert!(!request.contains(">47989<"));
                    assert!(!request.contains(">47991<"));
                    assert_eq!(request.contains(">47990<"), added == 10);
                    if added == 0 && !static_retry {
                        static_retry = true;
                        fault(725)
                    } else {
                        if added == 0 {
                            assert!(request.contains("Duration>0<"));
                        }
                        added += 1;
                        "<AddPortMappingResponse/>".into()
                    }
                } else {
                    assert!(request.contains("DeletePortMapping") && request.contains(">47984<"));
                    removed += 1;
                    "<DeletePortMappingResponse/>".into()
                };
                let payload = format!("<Envelope><Body>{reply}</Body></Envelope>");
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
                .unwrap();
                if removed > 0 {
                    break;
                }
            }
            (added, removed)
        });
        let mut router = Some(Router {
            gateway,
            local: addr.ip(),
            tag: "fixture".into(),
            owned: vec![],
        });
        let (_stop, signal) = mpsc::channel();
        let log = Logger::new(|_| Ok(()));
        for forward in [false, true] {
            refresh(&mut router, 47989, forward, &signal, &log).unwrap();
        }
        let r = router.unwrap();
        assert_eq!(r.owned.len(), 6);
        r.release(&log);
        assert_eq!(server.join().unwrap(), (11, 1));
    }
}

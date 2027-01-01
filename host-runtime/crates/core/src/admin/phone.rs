//! Restricted HTTPS entry point for phone pairing. The management listener
//! retains its separate bind, peer grant, host checks and administrator scope.
use super::*;
use crate::{ApprovalRequest, PairingService};
use serde::Deserialize;
use std::net::Ipv4Addr;
use zeroize::Zeroizing;

impl AdminService {
    pub fn start_phone_pairing(
        &mut self,
        pairing: &mut PairingService,
        network: &dyn TcpServiceNetwork,
        bind: SocketAddr,
    ) -> Result<SocketAddr, Error> {
        if !pairing.handler.pairing.network_options()?.phone_pairing {
            return Err("LAN phone pairing is disabled".into());
        }
        if !Arc::ptr_eq(&self.console.pairing, &pairing.handler.pairing) {
            return Err("phone approval must share the pairing authority".into());
        }
        // The host checks the actual TCP destination and source subnet
        // separately from GameStream and local administrator grants.
        let listener = network.listen_tcp(bind, &Purpose::new("Phone pairing HTTPS")?)?;
        let address = listener.local_addr();
        let handler = self.console.clone();
        self._workers.start(
            "phone",
            address.port(),
            listener.into_polling()?,
            move |peer, wire, logger| handler.serve(wire, logger, Some(address.port()), peer),
        )?;
        pairing.set_qr_port(address.port())?;
        Ok(address)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum DecisionRequest {
    Review {
        request: String,
    },
    Approve {
        request: String,
        ticket: u64,
        name: String,
    },
    Deny {
        request: String,
        ticket: u64,
    },
}

fn secret(raw: &str) -> Result<Zeroizing<[u8; 32]>, Fault> {
    if raw.len() != 64 {
        return Err(Fault::Invalid);
    }
    let mut secret = Zeroizing::new([0; 32]);
    data_encoding::HEXLOWER
        .decode_mut(raw.as_bytes(), &mut secret[..])
        .map_err(|_| Fault::Invalid)?;
    Ok(secret)
}

impl Console {
    pub(super) fn check_phone_request(&self, req: &Request, port: u16) -> Result<(), Fault> {
        let host = req.header("host");
        let address = host.parse::<SocketAddr>().map_err(|_| Fault::Forbidden)?;
        let allowed = matches!(address.ip(), std::net::IpAddr::V4(ip) if ip.is_private() || ip == Ipv4Addr::LOCALHOST);
        if !allowed
            || address.port() != port
            || host != address.to_string()
            || req.headers.contains_key("authorization")
            || !self.pairing.qr_allowed()
        {
            return Err(Fault::Forbidden);
        }
        // This allowlist runs before asset fallback, setup, API tokens or
        // dispatch. New console APIs are inaccessible here by default.
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/pair/qr" | "/api/auth/status" | "/api/csrf-token" | "/api/configLocale") => {
                Ok(())
            }
            ("GET", path)
                if path.starts_with("/assets/")
                    || path == format!("/{}.webmanifest", crate::product().id)
                    || path.starts_with(&format!("/{}/", crate::product().id)) =>
            {
                Ok(())
            }
            ("POST", "/api/auth/login" | "/api/pairing/qr")
                if req.header("origin") == format!("https://{host}") =>
            {
                Ok(())
            }
            _ => Err(Fault::Forbidden),
        }
    }

    pub(super) fn phone_request(&self, raw: &str) -> Result<ApprovalRequest, Fault> {
        self.pairing
            .qr_request(&*secret(raw)?)
            .ok_or(Fault::Conflict)
    }

    pub(super) fn phone_decision(&self, req: &Request) -> Result<Value, Fault> {
        let (raw, ticket, name) = match req.json_as::<DecisionRequest>()? {
            DecisionRequest::Review { request } => {
                let pending = self.phone_request(&request)?;
                let host = self.pairing.config.snapshot()?.value.sunshine_name;
                return Ok(json!({"ticket":pending.ticket,"peer":pending.peer,"host":host}));
            }
            DecisionRequest::Approve {
                request,
                ticket,
                name,
            } => (request, ticket, Some(name)),
            DecisionRequest::Deny { request, ticket } => (request, ticket, None),
        };
        if name.is_some()
            && !self
                .phone_grants
                .lock()
                .map_err(|_| Fault::Unavailable)?
                .remove(&ticket)
                .is_some_and(|at| at.elapsed().as_secs() < 90)
        {
            return Err(Fault::OwnerRequired);
        }
        if !self
            .pairing
            .decide_qr(ticket, &*secret(&raw)?, name.as_deref())
        {
            return Err(Fault::Conflict);
        }
        Ok(json!({"status":true}))
    }
}

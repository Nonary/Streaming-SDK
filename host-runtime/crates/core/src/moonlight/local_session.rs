//! Bind a launcher and an isolated seat to the same active, authorized stream.
use super::Sessions;
#[cfg(any(windows, target_os = "linux"))]
use super::{local::Source, negotiation::Mode};
use std::{io, sync::Arc};

use data_encoding::HEXLOWER;
use zeroize::Zeroizing;

#[cfg(windows)]
#[allow(unsafe_code)]
mod pointer;
#[cfg(windows)]
pub(super) use pointer::PointerMode;

pub(super) const ENV: &str = "STREAMING_LAUNCH_V1";

// Only the launcher command receives the private half. The retained application
// stores just the public binding, never a paired client's private key.
#[derive(Clone)]
pub(super) struct LauncherGrant(Arc<Zeroizing<String>>);
impl LauncherGrant {
    pub(super) fn value(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for LauncherGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LauncherGrant([redacted])")
    }
}

#[derive(Clone, Debug)]
pub(super) struct LauncherDevice {
    leaf: Vec<u8>,
    route: String,
    owner: [u8; 32],
    client: Arc<[u8]>,
    #[cfg(windows)]
    pub(super) pointer: Option<Arc<PointerMode>>,
}

impl super::PlayClaim {
    pub(super) fn launcher_grant(&self, pairing: &crate::Pairing) -> io::Result<LauncherGrant> {
        let runtime = &self.runtime;
        if !Arc::ptr_eq(&runtime.primary, &self.channel) || runtime.https_port == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let owner = self
            .channel
            .lock()
            .as_ref()
            .filter(|s| Arc::ptr_eq(&self.generation, &s.cancelled))
            .map(|s| s.owner)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let host = &pairing.host;
        let client = host
            .records
            .get(&format!("devices/{}", HEXLOWER.encode(&owner)))
            .map_err(io::Error::other)?
            .filter(|der| super::certificate_id(der) == owner)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        if !host.trusted(&client).map_err(io::Error::other)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
        let cert = rcgen::CertificateParams::default()
            .self_signed(&key)
            .map_err(io::Error::other)?;
        let grant = Zeroizing::new(format!(
            "{}:{}:{}:{}:{}:{}",
            runtime.bind.port(),
            HEXLOWER.encode(host.id.as_bytes()),
            runtime.https_port,
            HEXLOWER.encode(cert.der()),
            Zeroizing::new(HEXLOWER.encode(key.serialized_der())).as_str(),
            HEXLOWER.encode(host.cert.as_ref())
        ));
        #[cfg(windows)]
        let pointer = PointerMode::new(cert.der(), &runtime.logger).map(Arc::new);
        let mut slot = self.channel.lock();
        let app = slot
            .as_mut()
            .filter(|s| {
                Arc::ptr_eq(&self.generation, &s.cancelled)
                    && !s.cancelled.load(std::sync::atomic::Ordering::Acquire)
                    && s.owner == owner
            })
            .and_then(|s| s.app.as_mut())
            .filter(|a| a.hosted_viewer)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        app.launcher_device = Some(LauncherDevice {
            leaf: cert.der().to_vec(),
            route: pairing
                .extensions
                .viewer
                .as_ref()
                .map(|v| v.route.clone())
                .ok_or(io::ErrorKind::PermissionDenied)?,
            owner,
            client: client.into(),
            #[cfg(windows)]
            pointer,
        });
        Ok(LauncherGrant(Arc::new(grant)))
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn local_viewer(&self, source: Arc<Source>) -> io::Result<Arc<Source>> {
        let mut slot = self.channel.lock();
        let app = slot
            .as_mut()
            .filter(|s| Arc::ptr_eq(&s.cancelled, &self.generation))
            .and_then(|s| s.app.as_mut())
            .filter(|a| a.hosted_viewer)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        app.local_video = Some(source.clone());
        Ok(source)
    }
}

impl Sessions {
    // rustls has verified proof of possession. Delegate only these operations
    // on the loopback listener. Normal device revocation and per-operation
    // checks still run, using the current policy of the console stream owner.
    pub(crate) fn launcher_client(
        &self,
        peer: std::net::IpAddr,
        leaf: &[u8],
        route: &str,
    ) -> Option<Arc<[u8]>> {
        if !peer.is_loopback() {
            return None;
        }
        let slot = self.lock();
        let session = slot
            .as_ref()
            .filter(|s| s.active && !s.cancelled.load(std::sync::atomic::Ordering::Acquire))?;
        let device = session
            .app
            .as_ref()
            .filter(|a| a.hosted_viewer)?
            .launcher_device
            .as_ref()?;
        if !matches!(route, "/serverinfo" | "/applist" | "/appasset")
            && !matches!(
                route.strip_prefix(device.route.as_str()),
                Some("/serverinfo" | "/launch" | "/resume")
            )
        {
            return None;
        }
        (device.owner == session.owner && device.leaf == leaf).then(|| device.client.clone())
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn local_grant(
        &self,
        peer: std::net::IpAddr,
        owner: [u8; 32],
        key: &str,
        mode: Mode,
    ) -> Option<String> {
        let source = self
            .lock()
            .as_ref()
            .filter(|s| {
                s.active
                    && s.owner == owner
                    && !s.cancelled.load(std::sync::atomic::Ordering::Acquire)
            })
            .and_then(|s| s.app.as_ref())
            .filter(|a| a.hosted_viewer && peer.is_loopback())
            .and_then(|a| a.local_video.clone());
        if let Some(source) = source
            && let Ok(grant) = source.attach(key, mode, self.logger.clone())
        {
            return Some(grant);
        }
        let _ = self.logger.log_warning(
            "Local video unavailable",
            "No matching active launcher, viewer proof and render size",
            "The isolated desktop keeps ordinary encoded playback",
        );
        None
    }
}

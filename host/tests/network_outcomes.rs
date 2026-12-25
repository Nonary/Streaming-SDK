//! Exercise host-provisioned capabilities without opening network sockets.
use std::{
    error::Error,
    io::{self, Cursor, Read},
    net::SocketAddr,
};
use vibeshine_sdk::{
    network::{Network, NetworkError, NetworkResult, Purpose, TcpConnection, UdpConnection},
    rtsp::{Header, RtspConnection, RtspRequest, RtspResponse, RtspServer},
};

fn endpoint() -> SocketAddr {
    ([192, 0, 2, 1], 8554).into()
}

fn purpose() -> Purpose {
    Purpose::new("  Read preview status  ").unwrap()
}

// Only the fake host binds the plugin identity. The two callers supply the
// same endpoint and purpose, neither of which can select another grant.
struct PluginNetwork(&'static str);

impl Network for PluginNetwork {
    fn connect_tcp(
        &self,
        peer: SocketAddr,
        purpose: &Purpose,
    ) -> NetworkResult<Box<dyn TcpConnection>> {
        assert_eq!(purpose.as_str(), "Read preview status");
        if self.0 != "preview" || peer != endpoint() {
            return Err(NetworkError::Denied {
                reason: "preview-grant-required",
                audit_id: 41,
            });
        }
        Ok(Box::new(Cursor::new(b"ready".to_vec())))
    }

    fn connect_udp(&self, peer: SocketAddr, _: &Purpose) -> NetworkResult<Box<dyn UdpConnection>> {
        assert_eq!((self.0, peer), ("preview", endpoint()));
        Err(NetworkError::Io {
            source: io::Error::new(io::ErrorKind::TimedOut, "preview setup timed out"),
            audit_id: 42,
        })
    }

    fn serve_rtsp(&self, bind: SocketAddr, _: &Purpose) -> NetworkResult<Box<dyn RtspServer>> {
        assert_eq!((self.0, bind), ("preview", endpoint()));
        Ok(Box::new(PreviewServer))
    }
}

#[test]
fn a_denial_is_local_to_the_plugin_and_carries_the_host_explanation() {
    let preview: &dyn Network = &PluginNetwork("preview");
    let other: &dyn Network = &PluginNetwork("other");
    let purpose = purpose();
    let mut existing = preview.connect_tcp(endpoint(), &purpose).unwrap();
    let denied = other
        .connect_tcp(endpoint(), &purpose)
        .err()
        .expect("missing grant");
    assert!(matches!(
        denied,
        NetworkError::Denied {
            reason: "preview-grant-required",
            audit_id: 41
        }
    ));
    assert!(denied.source().is_none());
    assert!(denied.to_string().contains("preview-grant-required"));
    assert!(denied.to_string().contains("audit 41"));

    let mut status = String::new();
    existing.read_to_string(&mut status).unwrap();
    assert_eq!(status, "ready");
    assert!(preview.connect_tcp(endpoint(), &purpose).is_ok());
}

#[test]
fn setup_io_retains_its_source_and_separate_audit_id() {
    let network: &dyn Network = &PluginNetwork("preview");
    let error = network
        .connect_udp(endpoint(), &purpose())
        .err()
        .expect("setup failure");
    assert!(matches!(error, NetworkError::Io { audit_id: 42, .. }));
    let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(source.kind(), io::ErrorKind::TimedOut);
    assert_eq!(source.to_string(), "preview setup timed out");
    assert!(error.to_string().contains("preview setup timed out"));
    assert!(error.to_string().contains("audit 42"));
}

#[cfg(all(target_os = "linux", feature = "worker"))]
#[test]
fn worker_open_errors_keep_the_host_outcome_after_serialization() {
    use vibeshine_sdk::network::streaming::OpenError;

    fn round_trip(error: NetworkError) -> OpenError {
        let bytes = serde_json::to_vec(&OpenError::from(error)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    let denied = PluginNetwork("other")
        .connect_tcp(endpoint(), &purpose())
        .err()
        .unwrap();
    let failed = PluginNetwork("preview")
        .connect_udp(endpoint(), &purpose())
        .err()
        .unwrap();
    assert!(matches!(round_trip(denied),
        OpenError::Denied { reason, audit_id: 41 } if reason == "preview-grant-required"));
    assert!(matches!(round_trip(failed),
        OpenError::NetworkIo { message, audit_id: 42 } if message == "preview setup timed out"));
}

struct PreviewServer;
impl RtspServer for PreviewServer {
    fn local_addr(&self) -> SocketAddr {
        endpoint()
    }

    fn try_accept(&self) -> NetworkResult<Option<Box<dyn RtspConnection>>> {
        let request = RtspRequest {
            method: "OPTIONS".into(),
            target: "*".into(),
            cseq: 7,
            headers: vec![Header::new("User-Agent", "fixture").unwrap()],
            body: vec![],
        };
        Ok(Some(Box::new(PreviewConnection(Some(request)))))
    }
}

struct PreviewConnection(Option<RtspRequest>);
impl RtspConnection for PreviewConnection {
    fn peer_addr(&self) -> SocketAddr {
        ([192, 0, 2, 2], 50000).into()
    }

    fn serve_next(
        &mut self,
        reply: &mut dyn FnMut(&RtspRequest) -> RtspResponse,
    ) -> NetworkResult<bool> {
        let Some(request) = self.0.take() else {
            return Ok(false);
        };
        let response = reply(&request);
        assert_eq!(
            response.headers(),
            &[Header::new("Public", "OPTIONS").unwrap()]
        );
        Ok(true)
    }
}

#[test]
fn rtsp_clean_end_is_success_without_an_extra_reply() {
    let network: &dyn Network = &PluginNetwork("preview");
    let server = network
        .serve_rtsp(endpoint(), &Purpose::new("Serve preview controls").unwrap())
        .unwrap();
    let mut connection = server.try_accept().unwrap().unwrap();
    let mut seen = Vec::new();
    let mut handler = |request: &RtspRequest| {
        seen.push(request.cseq);
        assert_eq!(request.header("user-agent"), Some("fixture"));
        RtspResponse::ok().with_header("Public", "OPTIONS").unwrap()
    };
    assert!(matches!(connection.serve_next(&mut handler), Ok(true)));
    assert!(matches!(connection.serve_next(&mut handler), Ok(false)));
    assert_eq!(seen, [7]);
}

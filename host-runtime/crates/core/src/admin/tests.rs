use super::*;
use crate::{
    tests::{Database, TestVault},
    web::complete_connection,
};
use std::{
    io::{self, Read},
    net::Ipv4Addr,
    num::NonZeroUsize,
    sync::mpsc,
};
use streaming_host_sdk::logging::Diagnostic;
use streaming_host_services::{
    MemoryAuditRecorder, NetworkHost, PluginNetworkGrants, StderrEmergencyLog,
};

#[test]
fn management_tls_read_failure_is_not_a_malformed_request() {
    struct RejectedTls;
    impl Read for RejectedTls {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                rustls::Error::General("private TLS detail".into()),
            ))
        }
    }
    impl Write for RejectedTls {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("transport failure is not a management response")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let db = Database::new();
    let protected = Arc::new(TestVault::default());
    let pairing =
        Arc::new(Pairing::open_with_protected(&db.0, protected.as_ref(), |_| {}).unwrap());
    let assets = db.0.with_extension("admin-assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("index.html"), "test").unwrap();
    let host = NetworkHost::new(
        Arc::new(MemoryAuditRecorder::new(NonZeroUsize::new(16).unwrap())),
        Arc::new(StderrEmergencyLog),
    );
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut grants = PluginNetworkGrants::default();
    grants.allow_tcp_listen(bind, [Ipv4Addr::LOCALHOST.into()]);
    let network = host.plugin_network("management test", grants);
    let admin = AdminService::start(pairing, protected, &network, bind, &assets, 0).unwrap();

    let (send, warnings) = mpsc::channel();
    let logger = Logger::with_diagnostics(move |record| {
        if let Diagnostic::Warning(w) = record {
            send.send(w.clone()).unwrap();
        }
        Ok(())
    });
    let result = admin.console.serve(
        Box::new(RejectedTls),
        &logger,
        None,
        Ipv4Addr::LOCALHOST.into(),
    );
    let error = complete_connection(&logger, result).unwrap_err();
    let error = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.get_ref().unwrap().is::<rustls::Error>());
    let warning = warnings.try_recv().unwrap();
    assert_eq!(warning.operation, "web.connection");
    assert_eq!(warning.reason, "TLS handshake or record processing failed");
    assert!(warnings.try_recv().is_err());

    drop(admin);
    fs::remove_dir_all(assets).unwrap();
}

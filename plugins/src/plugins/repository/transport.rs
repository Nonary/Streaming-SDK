//! HTTPS directory transport for signed repositories. Only the parser accepts user
//! input; the caller appends fixed paths or validated hexadecimal digests.
use super::{Problem, Result};
use crate::plugins::protocol::progress;
use std::{
    io::Read,
    net::{Ipv4Addr, Ipv6Addr},
    time::Duration,
};

// Parse only the repository address grammar, not a browser URL. In particular reject
// dot segments, escapes and backslashes *before* any library could normalize them.
pub(super) fn canonical(address: &str) -> Result<String> {
    if address.len() > 2048
        || !address.bytes().all(|b| b.is_ascii_graphic())
        || address.contains(['@', '?', '#', '%', '\\'])
        || !address
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        return Err(Problem::BadAddress.into());
    }
    let uri: ureq::http::Uri = address.parse().map_err(|_| Problem::BadAddress)?;
    let authority = uri.authority().ok_or(Problem::BadAddress)?.as_str();
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, rest) = v6.split_once(']').ok_or(Problem::BadAddress)?;
        let parsed: Ipv6Addr = host.parse().map_err(|_| Problem::BadAddress)?;
        (format!("[{parsed}]"), rest)
    } else {
        let (host, rest) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.is_empty()
            || host.len() > 253
            || host.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(Problem::BadAddress.into());
        }
        // Reject ambiguous legacy IPv4 spellings that OS resolvers might interpret as
        // decimal/octal/hex addresses rather than DNS names.
        if host.split('.').all(|label| {
            label.bytes().all(|b| b.is_ascii_digit())
                || label
                    .to_ascii_lowercase()
                    .strip_prefix("0x")
                    .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_hexdigit()))
        }) && host.parse::<Ipv4Addr>().is_err()
        {
            return Err(Problem::BadAddress.into());
        }
        (host.to_ascii_lowercase(), rest)
    };
    let port = match port {
        "" => String::new(),
        p => {
            let digits = p.strip_prefix(':').ok_or(Problem::BadAddress)?;
            if !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Problem::BadAddress.into());
            }
            match digits.parse::<u16>().map_err(|_| Problem::BadAddress)? {
                0 => return Err(Problem::BadAddress.into()),
                443 => String::new(),
                n => format!(":{n}"),
            }
        }
    };
    let path = uri.path();
    if path.contains("//")
        || path.split('/').any(|p| {
            matches!(p, "." | "..")
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        })
    {
        return Err(Problem::BadAddress.into());
    }
    let result = format!("https://{host}{port}{}/", path.trim_end_matches('/'));
    if result.len() > 2048 {
        return Err(Problem::BadAddress.into());
    }
    Ok(result)
}

fn agent(deadline: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig};
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(deadline))
        .timeout_connect(Some(Duration::from_secs(5)))
        .max_response_header_size(16 * 1024)
        .accept_encoding("identity")
        .proxy(None)
        .build();
    ureq::Agent::new_with_config(config)
}

pub(super) fn get(address: &str, limit: usize) -> Result<Vec<u8>> {
    let mut res = agent(Duration::from_secs(15))
        .get(address)
        .call()
        .map_err(|_| Problem::Offline)?;
    match res.status().as_u16() {
        200 => (),
        300..=399 => return Err(Problem::BadAddress.into()),
        404 | 410 => return Err(Problem::NotAvailable.into()),
        _ => return Err(Problem::Offline.into()),
    }
    let declared = res
        .headers()
        .get("content-length")
        .map(|h| {
            h.to_str()
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or(Problem::BadCatalog)
        })
        .transpose()?;
    let module_download = address.ends_with(".m7");
    read_body(res.body_mut().as_reader(), limit, declared, |percent| {
        if module_download {
            progress("downloading", percent);
        }
    })
}

fn read_body(
    reader: impl Read,
    limit: usize,
    declared: Option<u64>,
    mut report: impl FnMut(i32),
) -> Result<Vec<u8>> {
    if declared.is_some_and(|size| size > limit as u64) {
        return Err(Problem::Limit.into());
    }
    // Consume at most one byte beyond the cap, even on chunked responses. The
    // transport's global deadline does not restart between reads.
    let mut reader = reader.take((limit + 1) as u64);
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    let mut last_bucket = None;
    loop {
        let n = reader.read(&mut chunk).map_err(|_| Problem::Offline)?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > limit {
            return Err(Problem::Limit.into());
        }
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(total) = declared.filter(|&n| n != 0) {
            if bytes.len() as u64 > total {
                return Err(Problem::Offline.into());
            }
            let percent = (100 * bytes.len() as u64 / total) as i32;
            // At most five events per download, with measured bytes (not estimated time).
            let bucket = Some(percent / 25);
            if bucket != last_bucket {
                report(percent);
                last_bucket = bucket;
            }
        }
    }
    if declared.is_some_and(|size| bytes.len() as u64 != size) {
        return Err(Problem::Offline.into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_tls_peer_cannot_hold_a_repository_request_open() {
        // The kernel accepts the TCP connection but nobody answers the TLS hello.
        // Keep the listener alive past the shorter budget used for this test.
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = format!("https://{}/index.json", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let err = agent(Duration::from_millis(100))
                .get(&address)
                .call()
                .unwrap_err();
            let _ = tx.send(err);
        });
        let error = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("request exceeded its deadline");
        assert!(matches!(error, ureq::Error::Timeout(_)), "{error:?}");
    }

    #[test]
    fn enforce_limits_during_reads_even_without_content_length() {
        let data = [0; 2560];
        for size in [None, Some(2560)] {
            let mut percents = vec![];
            assert_eq!(
                read_body(&data[..], 2560, size, |n| percents.push(n)).unwrap(),
                data
            );
            assert_eq!(
                percents,
                if size.is_some() {
                    vec![40, 80, 100]
                } else {
                    vec![]
                }
            );
        }
        for declared in [None, Some(999), Some(2560)] {
            let r = read_body(&data[..], 1024, declared, |_| {});
            assert!(r.is_err());
        }
        let short = read_body(&data[..10], 1024, Some(11), |_| {}).unwrap_err();
        assert_eq!(short.downcast_ref::<Problem>(), Some(&Problem::Offline));
        // A failed body read cannot be mistaken for a complete response.
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::TimedOut.into())
            }
        }
        let timeout = read_body(Broken, 1024, None, |_| {}).unwrap_err();
        assert_eq!(timeout.downcast_ref::<Problem>(), Some(&Problem::Offline));
    }
}

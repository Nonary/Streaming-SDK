use super::protocol::*;
use std::io::{self, BufRead, BufReader, Read};

pub fn parse(wire: &mut impl Read) -> io::Result<Option<(Call, Vec<u8>)>> {
    let mut input = BufReader::new(wire);
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        let count = input
            .by_ref()
            .take((HEAD - bytes.len()) as u64)
            .read_until(b'\n', &mut bytes)?;
        if count == 0 && bytes.is_empty() {
            return Ok(None);
        }
        if count == 0 || bytes.len() >= HEAD {
            return Err(invalid());
        }
    }
    let mut buffer = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut buffer);
    if !req.parse(&bytes).map_err(|_| invalid())?.is_complete() {
        return Err(invalid());
    }
    let mut headers = std::collections::HashMap::new();
    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        let value = std::str::from_utf8(h.value).map_err(|_| invalid())?;
        if name == "transfer-encoding" || headers.insert(name, value.to_owned()).is_some() {
            return Err(invalid());
        }
    }
    let length = headers
        .get("content-length")
        .map(|s| s.parse::<usize>())
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or(0);
    if length > BODY {
        return Err(invalid());
    }
    headers.retain(|k, _| HEADER_NAMES.contains(&k.as_str()));
    let target = req.path.ok_or_else(invalid)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let operation = Operation::from_http(req.method.ok_or_else(invalid)?, path);
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    Ok(Some((
        Call {
            operation,
            query: query.to_string(),
            headers,
            length,
        },
        body,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framed_preference_is_a_typed_operation_with_no_caller_identity() {
        let mut request=&b"PATCH /api/config HTTP/1.1\r\nHost: localhost\r\nX-Role: fixture\r\nContent-Length: 2\r\n\r\n{}"[..];
        let (call, body) = parse(&mut request).unwrap().unwrap();
        assert_eq!(body, b"{}");
        assert_eq!(call.headers.len(), 1);
        assert_eq!(call.headers["host"], "localhost");
        assert_eq!(
            call.operation.route().unwrap(),
            ("PATCH", "/api/config".into())
        );
    }
    #[test]
    fn malformed_or_ambiguous_framing_stops_before_dispatch() {
        for headers in [
            "Host: a\r\nHost: b",
            "Content-Length: 2",
            "Transfer-Encoding: chunked",
            "Content-Length: 99999999",
        ] {
            let wire = format!("POST /fixture HTTP/1.1\r\n{headers}\r\n\r\n");
            assert!(parse(&mut wire.as_bytes()).is_err());
        }
    }
}

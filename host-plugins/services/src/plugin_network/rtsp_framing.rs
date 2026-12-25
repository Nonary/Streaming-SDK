use std::io::{self, BufRead, Read, Write};
use std::str::FromStr;

use vibeshine_sdk::rtsp::{
    Header, MAX_BODY_BYTES, MAX_HEADER_BYTES, RtspRequest, RtspResponse, is_token,
};

#[derive(Debug)]
pub(super) enum FrameError {
    Invalid(&'static str),
    Io(io::Error),
}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) fn read_request(reader: &mut impl BufRead) -> Result<Option<RtspRequest>, FrameError> {
    let mut line = Vec::new();
    let mut remaining = MAX_HEADER_BYTES;
    let Some(first) = read_line(reader, &mut line, &mut remaining)? else {
        return Ok(None);
    };
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some("RTSP/1.0"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(FrameError::Invalid("invalid RTSP/1.0 request line"));
    };
    if !is_token(method) || target.is_empty() || !target.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(FrameError::Invalid("invalid RTSP method or target"));
    }
    let method = method.to_owned();
    let target = target.to_owned();
    let mut headers = Vec::new();
    let mut cseq = None;
    let mut content_length = None;
    loop {
        let line = read_line(reader, &mut line, &mut remaining)?
            .ok_or(FrameError::Invalid("truncated RTSP headers"))?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or(FrameError::Invalid("invalid RTSP header"))?;
        let value = value.trim_matches([' ', '\t']);
        if name.eq_ignore_ascii_case("CSeq") {
            cseq = Some(
                parse_once(cseq, value)
                    .ok_or(FrameError::Invalid("invalid or repeated RTSP CSeq"))?,
            );
        } else if name.eq_ignore_ascii_case("Content-Length") {
            content_length = Some(parse_once(content_length, value).ok_or(FrameError::Invalid(
                "invalid or repeated RTSP Content-Length",
            ))?);
        } else if name.eq_ignore_ascii_case("Transfer-Encoding")
            || name.eq_ignore_ascii_case("Upgrade")
        {
            return Err(FrameError::Invalid("unsupported RTSP framing header"));
        }
        headers.push(
            Header::new(name, value).map_err(|_| FrameError::Invalid("invalid RTSP header"))?,
        );
    }
    let cseq = cseq.ok_or(FrameError::Invalid("missing RTSP CSeq"))?;
    let length = content_length.unwrap_or(0);
    if length > MAX_BODY_BYTES {
        return Err(FrameError::Invalid("RTSP body exceeds size limit"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            FrameError::Invalid("truncated RTSP body")
        } else {
            error.into()
        }
    })?;
    Ok(Some(RtspRequest {
        method,
        target,
        cseq,
        headers,
        body,
    }))
}

fn read_line<'a>(
    reader: &mut impl BufRead,
    buffer: &'a mut Vec<u8>,
    remaining: &mut usize,
) -> Result<Option<&'a str>, FrameError> {
    if *remaining == 0 {
        return Err(FrameError::Invalid("RTSP headers exceed size limit"));
    }
    buffer.clear();
    let read = reader.take(*remaining as u64).read_until(b'\n', buffer)?;
    *remaining -= read;
    if read == 0 {
        return Ok(None);
    }
    let line = match buffer.strip_suffix(b"\r\n") {
        Some(line) => line,
        None if *remaining == 0 => {
            return Err(FrameError::Invalid("RTSP headers exceed size limit"));
        }
        None => return Err(FrameError::Invalid("RTSP line is missing CRLF")),
    };
    std::str::from_utf8(line)
        .map(Some)
        .map_err(|_| FrameError::Invalid("invalid RTSP text"))
}

fn parse_once<T: FromStr>(previous: Option<T>, value: &str) -> Option<T> {
    if previous.is_some() || value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(super) fn write_response(
    writer: &mut impl Write,
    cseq: u32,
    response: &RtspResponse,
) -> io::Result<()> {
    writer.write_all(&encode_response(cseq, response))
}

pub(super) fn encode_response(cseq: u32, response: &RtspResponse) -> Vec<u8> {
    let mut wire = Vec::new();
    write!(
        wire,
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: {}\r\n",
        response.body().len()
    )
    .expect("writing to Vec cannot fail");
    for header in response.headers() {
        write!(wire, "{}: {}\r\n", header.name(), header.value())
            .expect("writing to Vec cannot fail");
    }
    wire.extend_from_slice(b"\r\n");
    wire.extend_from_slice(response.body());
    wire
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_oversized_frames() {
        let oversized = format!(
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES)
        );
        let large_body = format!(
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        for request in [
            "OPTIONS * RTSP/1.0\nCSeq: 1\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\ncseq: 1\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\nCSeq: +1\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\ncontent-length: 0\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nTransfer-Encoding: chunked\r\n\r\n",
            "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 2\r\n\r\nx",
            &oversized,
            &large_body,
        ] {
            assert!(matches!(
                read_request(&mut request.as_bytes()),
                Err(FrameError::Invalid(_))
            ));
        }
    }
}

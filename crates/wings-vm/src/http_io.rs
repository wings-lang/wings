//! `io.http` asynchronous host capability: a bounded plain-HTTP/1.1 client.
//!
//! Requests and responses are canonical-shaped JSON text so Wings actors can
//! build them with the `json` type and decode replies with the same accessors:
//!
//! - payload: `{"method": "POST", "url": "http://host/path", "body": "..."}`
//!   (`method` and `body` optional, defaulting to `GET` and empty)
//! - response: `{"status": 200, "body": "..."}`
//!
//! The implementation is deliberately strict instead of featureful: only the
//! `http` scheme (TLS remains a documented boundary), no redirects, no
//! connection reuse, response bodies must be valid UTF-8 and fit the response
//! budget. Every read/write stage observes the caller's deadline and
//! cancellation between bounded chunks, so the job never outlives its request
//! beyond one in-flight socket operation.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::{AsyncHostCapability, HostcallContext, HostcallError, HostcallResponse};

const MAX_URL_BYTES: usize = 2048;
const MAX_HEADER_BYTES: usize = 8 << 10;
const MAX_BODY_BYTES: usize = 48 << 10;
const IO_CHUNK: Duration = Duration::from_millis(20);

/// Registered name of the HTTP capability.
pub const HTTP_IO_CAPABILITY: &str = "io.http";

/// Bounded plain-HTTP client for the asynchronous driver pool.
pub struct HttpIoCapability;

impl AsyncHostCapability for HttpIoCapability {
    fn name(&self) -> &str {
        HTTP_IO_CAPABILITY
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let text = std::str::from_utf8(payload)
            .map_err(|_| HostcallError::ExecutionFailed("io.http payload must be UTF-8".into()))?;
        let request = parse_request(text)?;
        context.check_control()?;
        let response = exchange(context, &request)?;
        context.respond_owned(response)
    }
}

struct Request {
    method: String,
    host: String,
    port: u16,
    target: String,
    body: String,
}

fn invalid(message: &str) -> HostcallError {
    HostcallError::ExecutionFailed(format!("io.http invalid request: {message}"))
}

fn parse_request(text: &str) -> Result<Request, HostcallError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| invalid("payload must be a JSON object"))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid("payload must be a JSON object"))?;
    let url = object
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("missing string field 'url'"))?;
    if url.len() > MAX_URL_BYTES {
        return Err(invalid("url exceeds 2048 bytes"));
    }
    let method = object
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("GET");
    if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD") {
        return Err(invalid("method must be GET/POST/PUT/PATCH/DELETE/HEAD"));
    }
    let body = object
        .get("body")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    if body.len() > MAX_BODY_BYTES {
        return Err(invalid("body exceeds 48 KiB"));
    }
    let (host, port, target) = parse_url(url)?;
    Ok(Request {
        method: method.to_owned(),
        host,
        port,
        target,
        body,
    })
}

fn parse_url(url: &str) -> Result<(String, u16, String), HostcallError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| invalid("only the http scheme is supported"))?;
    if rest.starts_with('/') || rest.is_empty() {
        return Err(invalid("missing host"));
    }
    let (authority, target) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) {
        return Err(invalid("invalid authority"));
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let end = bracketed
            .find(']')
            .ok_or_else(|| invalid("unterminated IPv6 literal"))?;
        let host = &bracketed[..end];
        let tail = &bracketed[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(raw) => raw.parse::<u16>().map_err(|_| invalid("invalid port"))?,
            None if tail.is_empty() => 80,
            _ => return Err(invalid("invalid authority")),
        };
        (format!("[{host}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, raw)) if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) => {
                if host.is_empty() || host.contains(':') {
                    return Err(invalid("invalid authority"));
                }
                (
                    host.to_owned(),
                    raw.parse::<u16>().map_err(|_| invalid("invalid port"))?,
                )
            }
            _ if authority.contains(':') => return Err(invalid("invalid port")),
            _ => (authority.to_owned(), 80),
        }
    };
    if host.len() > 253 || target.len() > MAX_URL_BYTES {
        return Err(invalid("host or target too long"));
    }
    Ok((host, port, target.to_owned()))
}

fn connect(context: &HostcallContext<'_>, request: &Request) -> Result<TcpStream, HostcallError> {
    let bare_host = request.host.trim_matches(['[', ']']);
    let addresses = (bare_host, request.port)
        .to_socket_addrs()
        .map_err(|error| {
            HostcallError::ExecutionFailed(format!("io.http resolve failed: {error}"))
        })?;
    context.check_control()?;
    let remaining = context.deadline.saturating_duration_since(Instant::now());
    let timeout = remaining
        .min(Duration::from_secs(5))
        .max(Duration::from_millis(1));
    let mut last_error = None;
    for address in addresses {
        context.check_control()?;
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(HostcallError::ExecutionFailed(format!(
        "io.http connect failed: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no addresses".into())
    )))
}

/// Sends the request and reads the response in bounded chunks, applying a
/// short per-operation socket timeout derived from the caller's deadline so a
/// stalled peer cannot pin the driver thread past the request's expiry.
fn exchange(context: &HostcallContext<'_>, request: &Request) -> Result<Vec<u8>, HostcallError> {
    let mut stream = connect(context, request)?;
    stream
        .set_read_timeout(Some(IO_CHUNK))
        .and_then(|()| stream.set_write_timeout(Some(IO_CHUNK)))
        .map_err(|error| {
            HostcallError::ExecutionFailed(format!("io.http socket setup: {error}"))
        })?;
    let head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n",
        request.method,
        request.target,
        request.host,
        request.body.len(),
    );
    write_all_bounded(context, &mut stream, head.as_bytes())?;
    write_all_bounded(context, &mut stream, request.body.as_bytes())?;
    let head_bytes = read_head(context, &mut stream)?;
    let (status, content_length, chunked) = parse_head(&head_bytes)?;
    let mut body = Vec::new();
    // HEAD responses carry no body regardless of their content headers.
    if request.method != "HEAD" {
        if chunked {
            read_chunked(context, &mut stream, &mut body)?;
        } else if let Some(length) = content_length {
            read_exact_bounded(context, &mut stream, &mut body, length)?;
        } else {
            // Without a length or chunked framing the body is delimited by the
            // peer closing the connection, which the `Connection: close`
            // request header guarantees.
            read_to_close_bounded(context, &mut stream, &mut body)?;
        }
    }
    let body_text = String::from_utf8(body)
        .map_err(|_| HostcallError::ExecutionFailed("io.http response body is not UTF-8".into()))?;
    context.check_control()?;
    let escaped = serde_json::to_string(&body_text)
        .map_err(|_| HostcallError::ExecutionFailed("io.http response encode failed".into()))?;
    let mut rendered = String::with_capacity(escaped.len() + 32);
    rendered.push_str("{\"status\":");
    rendered.push_str(&status.to_string());
    rendered.push_str(",\"body\":");
    rendered.push_str(&escaped);
    rendered.push('}');
    Ok(rendered.into_bytes())
}

fn io_step(
    context: &HostcallContext<'_>,
    result: std::io::Result<usize>,
) -> Result<Option<usize>, HostcallError> {
    match result {
        Ok(count) => Ok(Some(count)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            context.check_control()?;
            Ok(None)
        }
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(None),
        Err(error) => Err(HostcallError::ExecutionFailed(format!(
            "io.http socket error: {error}"
        ))),
    }
}

fn write_all_bounded(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
    mut bytes: &[u8],
) -> Result<(), HostcallError> {
    while !bytes.is_empty() {
        context.check_control()?;
        match io_step(context, stream.write(bytes))? {
            Some(0) => {
                return Err(HostcallError::ExecutionFailed(
                    "io.http connection closed while writing".into(),
                ));
            }
            Some(written) => bytes = &bytes[written..],
            None => {}
        }
    }
    stream
        .flush()
        .map_err(|error| HostcallError::ExecutionFailed(format!("io.http flush: {error}")))
}

fn read_head(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
) -> Result<Vec<u8>, HostcallError> {
    let mut buffer = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        if buffer.len() >= MAX_HEADER_BYTES {
            return Err(HostcallError::ExecutionFailed(
                "io.http response headers exceed 8 KiB".into(),
            ));
        }
        context.check_control()?;
        match io_step(context, stream.read(&mut byte))? {
            Some(0) => {
                return Err(HostcallError::ExecutionFailed(
                    "io.http connection closed before response headers".into(),
                ));
            }
            Some(_) => {
                buffer.push(byte[0]);
                if buffer.ends_with(b"\r\n\r\n") {
                    return Ok(buffer);
                }
            }
            None => {}
        }
    }
}

fn read_exact_bounded(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
    body: &mut Vec<u8>,
    length: usize,
) -> Result<(), HostcallError> {
    if length > MAX_BODY_BYTES {
        return Err(HostcallError::ExecutionFailed(
            "io.http response body exceeds 48 KiB".into(),
        ));
    }
    body.reserve(length);
    let mut chunk = [0u8; 4096];
    while body.len() < length {
        context.check_control()?;
        let want = (length - body.len()).min(chunk.len());
        match io_step(context, stream.read(&mut chunk[..want]))? {
            Some(0) => {
                return Err(HostcallError::ExecutionFailed(
                    "io.http connection closed inside the response body".into(),
                ));
            }
            Some(read) => body.extend_from_slice(&chunk[..read]),
            None => {}
        }
    }
    Ok(())
}

fn read_line(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
) -> Result<(), HostcallError> {
    buffer.clear();
    let mut byte = [0u8; 1];
    loop {
        if buffer.len() > 1024 {
            return Err(HostcallError::ExecutionFailed(
                "io.http chunk header too long".into(),
            ));
        }
        context.check_control()?;
        match io_step(context, stream.read(&mut byte))? {
            Some(0) => {
                return Err(HostcallError::ExecutionFailed(
                    "io.http connection closed inside a chunked body".into(),
                ));
            }
            Some(_) => {
                buffer.push(byte[0]);
                if buffer.ends_with(b"\r\n") {
                    return Ok(());
                }
            }
            None => {}
        }
    }
}

fn read_chunked(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
    body: &mut Vec<u8>,
) -> Result<(), HostcallError> {
    let mut line = Vec::new();
    loop {
        read_line(context, stream, &mut line)?;
        let text = std::str::from_utf8(&line[..line.len().saturating_sub(2)])
            .map_err(|_| HostcallError::ExecutionFailed("io.http invalid chunk header".into()))?;
        let size_text = text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| HostcallError::ExecutionFailed("io.http invalid chunk size".into()))?;
        if size == 0 {
            // Consume trailers up to the terminating empty line.
            loop {
                read_line(context, stream, &mut line)?;
                if line == b"\r\n" {
                    return Ok(());
                }
            }
        }
        if body.len() + size > MAX_BODY_BYTES {
            return Err(HostcallError::ExecutionFailed(
                "io.http response body exceeds 48 KiB".into(),
            ));
        }
        let start = body.len();
        read_exact_bounded(context, stream, body, start + size)?;
        // Each chunk ends with a CRLF pair; reuse the exact reader with a
        // scratch buffer rather than duplicating the bounded read loop.
        let mut terminator = Vec::new();
        read_exact_bounded(context, stream, &mut terminator, 2)?;
        if terminator != b"\r\n" {
            return Err(HostcallError::ExecutionFailed(
                "io.http chunk missing CRLF terminator".into(),
            ));
        }
    }
}

fn read_to_close_bounded(
    context: &HostcallContext<'_>,
    stream: &mut TcpStream,
    body: &mut Vec<u8>,
) -> Result<(), HostcallError> {
    let mut chunk = [0u8; 4096];
    loop {
        if body.len() >= MAX_BODY_BYTES {
            return Err(HostcallError::ExecutionFailed(
                "io.http response body exceeds 48 KiB".into(),
            ));
        }
        context.check_control()?;
        match io_step(context, stream.read(&mut chunk))? {
            Some(0) => return Ok(()),
            Some(read) => body.extend_from_slice(&chunk[..read]),
            None => {}
        }
    }
}

fn parse_head(bytes: &[u8]) -> Result<(u16, Option<usize>, bool), HostcallError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| HostcallError::ExecutionFailed("io.http response head is not ASCII".into()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HostcallError::ExecutionFailed("io.http empty response".into()))?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1") {
        return Err(HostcallError::ExecutionFailed(
            "io.http response is not HTTP/1.x".into(),
        ));
    }
    let status = parts
        .next()
        .and_then(|raw| raw.parse::<u16>().ok())
        .ok_or_else(|| HostcallError::ExecutionFailed("io.http invalid status line".into()))?;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.trim().parse::<usize>().map_err(|_| {
                HostcallError::ExecutionFailed("io.http invalid content-length".into())
            })?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"));
        }
    }
    Ok((status, content_length, chunked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_request() {
        let request =
            parse_request(r#"{"url":"http://example.test/path"}"#).expect("minimal request");
        assert_eq!(request.method, "GET");
        assert_eq!(request.host, "example.test");
        assert_eq!(request.port, 80);
        assert_eq!(request.target, "/path");
        assert_eq!(request.body, "");
    }

    #[test]
    fn parses_full_request() {
        let request = parse_request(
            r#"{"method":"POST","url":"http://example.test:8080/notes?a=1","body":"{\"x\":1}"}"#,
        )
        .expect("full request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.host, "example.test");
        assert_eq!(request.port, 8080);
        assert_eq!(request.target, "/notes?a=1");
        assert_eq!(request.body, r#"{"x":1}"#);
    }

    #[test]
    fn accepts_every_supported_method() {
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"] {
            let payload = format!(r#"{{"method":"{method}","url":"http://example.test/"}}"#);
            assert_eq!(parse_request(&payload).expect(method).method, method);
        }
    }

    #[test]
    fn rejects_malformed_requests() {
        for payload in [
            "not json",
            r#"[1,2]"#,
            r#"{"method":"GET"}"#,
            r#"{"url":7}"#,
            r#"{"method":"TRACE","url":"http://example.test/"}"#,
            r#"{"method":"get","url":"http://example.test/"}"#,
        ] {
            assert!(parse_request(payload).is_err(), "accepted {payload}");
        }
        let long_url = format!(
            r#"{{"url":"http://example.test/{}"}}"#,
            "a".repeat(MAX_URL_BYTES)
        );
        assert!(parse_request(&long_url).is_err());
        let long_body = format!(
            r#"{{"url":"http://example.test/","body":"{}"}}"#,
            "b".repeat(MAX_BODY_BYTES + 1)
        );
        assert!(parse_request(&long_body).is_err());
    }

    #[test]
    fn parses_url_variants() {
        assert_eq!(
            parse_url("http://example.test").expect("bare host"),
            ("example.test".to_owned(), 80, "/".to_owned())
        );
        assert_eq!(
            parse_url("http://127.0.0.1:18940/notes/1").expect("ipv4"),
            ("127.0.0.1".to_owned(), 18940, "/notes/1".to_owned())
        );
        assert_eq!(
            parse_url("http://[::1]:8080/x").expect("ipv6 with port"),
            ("[::1]".to_owned(), 8080, "/x".to_owned())
        );
        assert_eq!(
            parse_url("http://[::1]/x").expect("ipv6 default port"),
            ("[::1]".to_owned(), 80, "/x".to_owned())
        );
    }

    #[test]
    fn rejects_invalid_urls() {
        for url in [
            "https://example.test/",
            "http://",
            "http:///path",
            "http://user@example.test/",
            "http://exam ple.test/",
            "http://example.test:abc/",
            "http://example.test:99999/",
            "http://[::1",
            "http://[::1]junk/",
        ] {
            assert!(parse_url(url).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn parses_response_heads() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n";
        assert_eq!(
            parse_head(plain).expect("plain head"),
            (200, Some(12), false)
        );

        let chunked = b"HTTP/1.0 404 Not Found\r\nTransfer-Encoding: gzip, Chunked\r\n\r\n";
        assert_eq!(
            parse_head(chunked).expect("chunked head"),
            (404, None, true)
        );

        let no_length = b"HTTP/1.1 201 Created\r\nDate: x\r\n\r\n";
        assert_eq!(
            parse_head(no_length).expect("close-delimited head"),
            (201, None, false)
        );
    }

    #[test]
    fn rejects_invalid_response_heads() {
        assert!(parse_head(b"XYZ 200 OK\r\n\r\n").is_err());
        assert!(parse_head(b"HTTP/1.1 nope OK\r\n\r\n").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n").is_err());
        assert!(parse_head(&[]).is_err());
    }
}

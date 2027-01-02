use super::*;

/// Compile-time 256-bit ASCII/byte membership table for O(1) validation.
#[derive(Clone, Copy)]
struct ByteSet([u64; 4]);

impl ByteSet {
    const fn empty() -> Self {
        Self([0; 4])
    }

    const fn with_byte(mut self, b: u8) -> Self {
        self.0[(b >> 6) as usize] |= 1u64 << (b & 63);
        self
    }

    const fn with_range(mut self, start: u8, end: u8) -> Self {
        let mut b = start;
        loop {
            self.0[(b >> 6) as usize] |= 1u64 << (b & 63);
            if b == end {
                break;
            }
            b += 1;
        }
        self
    }

    const fn with_bytes(mut self, bytes: &[u8]) -> Self {
        let mut i = 0;
        while i < bytes.len() {
            self = self.with_byte(bytes[i]);
            i += 1;
        }
        self
    }

    #[inline(always)]
    const fn contains(&self, b: u8) -> bool {
        (self.0[(b >> 6) as usize] & (1u64 << (b & 63))) != 0
    }

    #[inline]
    fn all(&self, bytes: &[u8]) -> bool {
        bytes.iter().all(|&b| self.contains(b))
    }
}

const HTTP_TOKEN_BYTES: ByteSet = ByteSet::empty()
    .with_range(b'0', b'9')
    .with_range(b'A', b'Z')
    .with_range(b'a', b'z')
    .with_bytes(b"!#$%&'*+-.^_`|~");

const POST_PATH_BYTES: ByteSet = ByteSet::empty()
    .with_range(b'0', b'9')
    .with_range(b'A', b'Z')
    .with_range(b'a', b'z')
    .with_bytes(b"_/")
    .with_byte(b'-');

const ROUTE_KEY_BYTES: ByteSet = ByteSet::empty().with_range(b'0', b'9').with_byte(b'-');

const MAX_DYNAMIC_KEY_LEN: usize = 24;

/// RFC 9110 token characters valid in a header field name. Names containing
/// whitespace or separators (notably `Transfer-Encoding :` with a space
/// before the colon) must never match the semantics-bearing checks below:
/// a fronting proxy that tolerates or strips such names would desynchronize
/// the body framing this server applies.
#[inline]
fn is_http_token(name: &str) -> bool {
    !name.is_empty() && HTTP_TOKEN_BYTES.all(name.as_bytes())
}

pub(super) struct HttpRequestHeaders<'a> {
    pub content_length: usize,
    pub close_conn: bool,
    host: Option<&'a str>,
    origin: Option<&'a str>,
    content_type: Option<&'a str>,
    authorization: Option<&'a str>,
    cacheable: bool,
}

impl HttpRequestHeaders<'_> {
    /// Restricts DNS-rebinding hostnames to the address accepted by this
    /// socket (plus `localhost`). Non-browser clients may omit Host on
    /// HTTP/1.0, but HTTP/1.1 requires exactly one valid field.
    pub fn validate_host(&self, version: &str, local_addr: SocketAddr) -> Result<(), &'static str> {
        let Some(host) = self.host else {
            return if version == "HTTP/1.1" {
                Err("missing Host header")
            } else {
                Ok(())
            };
        };
        let (name, port) = parse_authority(host).ok_or("invalid Host header")?;
        let normalized = name.strip_suffix('.').unwrap_or(name);
        let allowed = normalized.eq_ignore_ascii_case("localhost")
            || normalized
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip == local_addr.ip());
        if !allowed {
            return Err("Host is not allowed for this server");
        }
        if port.is_some_and(|port| port != local_addr.port()) {
            return Err("Host port does not match the listening socket");
        }
        Ok(())
    }

    /// A present Origin must be the same authority as Host. Requests without
    /// Origin remain available to non-browser clients; a cross-site browser
    /// fetch always exposes Origin (or the opaque `null` form) on POST.
    pub fn validate_origin(&self) -> Result<(), &'static str> {
        let Some(origin) = self.origin else {
            return Ok(());
        };
        let Some(host) = self.host else {
            return Err("Origin requires a matching Host header");
        };
        let (scheme, authority) = parse_origin(origin).ok_or("invalid Origin header")?;
        let (origin_host, origin_port) =
            parse_authority(authority).ok_or("invalid Origin header")?;
        let (host_name, host_port) = parse_authority(host).ok_or("invalid Host header")?;
        let same_host = origin_host.eq_ignore_ascii_case(host_name)
            || origin_host
                .strip_suffix('.')
                .unwrap_or(origin_host)
                .eq_ignore_ascii_case(host_name.strip_suffix('.').unwrap_or(host_name));
        if !same_host {
            return Err("cross-site Origin is not allowed");
        }
        let default_port = if scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        if origin_port.unwrap_or(default_port) != host_port.unwrap_or(default_port) {
            return Err("cross-site Origin is not allowed");
        }
        Ok(())
    }

    pub fn validate_rpc_content_type(&self) -> Result<(), &'static str> {
        let Some(content_type) = self.content_type else {
            return Err("Content-Type must be application/json");
        };
        let media_type = content_type.split(';').next().unwrap_or("").trim();
        if media_type.eq_ignore_ascii_case("application/json") {
            Ok(())
        } else {
            Err("Content-Type must be application/json")
        }
    }
}

fn parse_authority(value: &str) -> Option<(&str, Option<u16>)> {
    if value.is_empty() || value.contains('@') || value.contains('/') {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':'))
        {
            return None;
        }
        let suffix = &rest[close + 1..];
        let port = if suffix.is_empty() {
            None
        } else {
            let port = suffix.strip_prefix(':')?;
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port.parse::<u16>().ok()?)
        };
        return Some((host, port));
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            if host.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((host, Some(port.parse::<u16>().ok()?)))
        }
        Some(_) => None,
        None => Some((value, None)),
    }
}

fn parse_origin(value: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') || authority.contains('?') {
        return None;
    }
    Some((scheme, authority))
}

/// Validates framing and browser-facing request metadata in one pass.
/// Duplicate semantics-bearing fields are rejected rather than coalesced.
#[cfg(test)]
pub(super) fn scan_http_request_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
    initial_close: bool,
) -> Result<HttpRequestHeaders<'a>, &'static str> {
    scan_http_request_headers_with_limit(lines, initial_close, MAX_HTTP_BODY_BYTES)
}

fn scan_http_request_headers_with_limit<'a>(
    lines: impl Iterator<Item = &'a str>,
    initial_close: bool,
    max_body_bytes: usize,
) -> Result<HttpRequestHeaders<'a>, &'static str> {
    let mut content_length: Option<usize> = None;
    let mut saw_close = false;
    let mut close_conn = initial_close;
    let mut host = None;
    let mut origin = None;
    let mut content_type = None;
    let mut authorization = None;
    let mut cacheable = true;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err("malformed HTTP header");
        };
        if !is_http_token(name) {
            return Err("invalid HTTP header field name");
        }
        let val = val.trim();
        let name_bytes = name.as_bytes();
        match (name_bytes.len(), name_bytes[0] | 0x20) {
            (14, b'c') if name.eq_ignore_ascii_case("content-length") => {
                if content_length.is_some() {
                    return Err("duplicate Content-Length header");
                }
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("invalid or oversized Content-Length");
                }
                match val.parse::<usize>() {
                    Ok(len) if len <= max_body_bytes => content_length = Some(len),
                    _ => return Err("invalid or oversized Content-Length"),
                }
            }
            (4, b'h') if name.eq_ignore_ascii_case("host") => {
                if host.is_some() {
                    return Err("duplicate Host header");
                }
                host = Some(val);
            }
            (6, b'o') if name.eq_ignore_ascii_case("origin") => {
                cacheable = false;
                if origin.is_some() {
                    return Err("duplicate Origin header");
                }
                origin = Some(val);
            }
            (12, b'c') if name.eq_ignore_ascii_case("content-type") => {
                if content_type.is_some() {
                    return Err("duplicate Content-Type header");
                }
                content_type = Some(val);
            }
            (13, b'a') if name.eq_ignore_ascii_case("authorization") => {
                cacheable = false;
                if authorization.is_some() {
                    return Err("duplicate Authorization header");
                }
                authorization = Some(val);
            }
            (10, b'c') if name.eq_ignore_ascii_case("connection") => {
                for token in val.split(',') {
                    let token = token.trim();
                    if token.eq_ignore_ascii_case("close") {
                        saw_close = true;
                        close_conn = true;
                    } else if token.eq_ignore_ascii_case("keep-alive") && !saw_close {
                        close_conn = false;
                    }
                }
            }
            (17, b't') if name.eq_ignore_ascii_case("transfer-encoding") => {
                return Err("chunked Transfer-Encoding is not supported; use Content-Length");
            }
            (6, b'a') if name.eq_ignore_ascii_case("accept") => {}
            (15, b'a') if name.eq_ignore_ascii_case("accept-encoding") => {}
            (10, b'u') if name.eq_ignore_ascii_case("user-agent") => {}
            _ => {
                cacheable = false;
            }
        }
    }
    Ok(HttpRequestHeaders {
        content_length: content_length.unwrap_or(0),
        close_conn,
        host,
        origin,
        content_type,
        authorization,
        cacheable,
    })
}

const POST_HEAD_LIMIT: usize = 512;
const POST_PREFIX: &str = "POST ";

#[derive(Debug)]
pub(super) struct RequestHead<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub header_end: usize,
    pub body_len: usize,
    pub close_conn: bool,
    pub authorization: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub(super) enum HeadError {
    BadRequest(&'static str),
    Forbidden(&'static str),
    UnsupportedMediaType(&'static str),
}

pub(super) struct PostHead {
    address: SocketAddr,
    bytes: [u8; POST_HEAD_LIMIT],
    length: usize,
    path_end: usize,
    /// Optional byte range `[key_start..key_end)` inside `bytes` for a
    /// 3-segment dynamic route `/<lookup>/<key>/<action>`. When `key_start > 0`,
    /// `lookup` can match requests whose `<key>` varies while the prefix and
    /// remaining fixed header bytes match verbatim.
    key_start: usize,
    key_end: usize,
    body_len: usize,
}

/// Locates the `<key>` byte span (relative to `target`) when `target` is a
/// 3-segment dynamic route `/<lookup>/<key>/<action>` with a numeric key.
fn dynamic_route_key_span(target: &str) -> Option<(usize, usize)> {
    let rest = target.strip_prefix('/')?;
    let first_slash = rest.find('/')?;
    if first_slash == 0 {
        return None;
    }
    let after_lookup = &rest[first_slash + 1..];
    let second_slash = after_lookup.find('/')?;
    if second_slash == 0 || second_slash > MAX_DYNAMIC_KEY_LEN {
        return None;
    }
    let key = &after_lookup[..second_slash];
    let action = &after_lookup[second_slash + 1..];
    if action.is_empty() || action.contains('/') || !ROUTE_KEY_BYTES.all(key.as_bytes()) {
        return None;
    }
    let key_start = 1 + first_slash + 1;
    let key_end = key_start + second_slash;
    Some((key_start, key_end))
}

impl PostHead {
    fn remember(
        cache: &mut Option<Self>,
        address: SocketAddr,
        head: &str,
        target: &str,
        headers: &HttpRequestHeaders<'_>,
    ) {
        if !headers.cacheable
            || headers.close_conn
            || head.len() > POST_HEAD_LIMIT
            || !head
                .strip_prefix(POST_PREFIX)
                .is_some_and(|rest| rest.starts_with(target))
            || !target
                .strip_prefix('/')
                .is_some_and(|name| !name.is_empty() && POST_PATH_BYTES.all(name.as_bytes()))
        {
            return;
        }
        let (key_start, key_end) = dynamic_route_key_span(target).map_or((0, 0), |(s, e)| {
            (POST_PREFIX.len() + s, POST_PREFIX.len() + e)
        });
        let cached = cache.get_or_insert_with(|| Self {
            address,
            bytes: [0; POST_HEAD_LIMIT],
            length: 0,
            path_end: 0,
            key_start: 0,
            key_end: 0,
            body_len: 0,
        });
        cached.address = address;
        cached.bytes[..head.len()].copy_from_slice(head.as_bytes());
        cached.length = head.len();
        cached.path_end = POST_PREFIX.len() + target.len();
        cached.key_start = key_start;
        cached.key_end = key_end;
        cached.body_len = headers.content_length;
    }

    fn lookup<'a>(&self, address: SocketAddr, input: &'a [u8]) -> Option<RequestHead<'a>> {
        if address != self.address {
            return None;
        }
        if input.starts_with(&self.bytes[..self.length]) {
            return Some(RequestHead {
                method: "POST",
                path: std::str::from_utf8(&input[POST_PREFIX.len()..self.path_end]).ok()?,
                header_end: self.length,
                body_len: self.body_len,
                close_conn: false,
                authorization: None,
            });
        }
        if self.key_start == 0 {
            return None;
        }
        self.lookup_dynamic_route(input)
    }

    #[inline]
    fn lookup_dynamic_route<'a>(&self, input: &'a [u8]) -> Option<RequestHead<'a>> {
        let prefix = &self.bytes[..self.key_start];
        if !input.starts_with(prefix) {
            return None;
        }
        let tail = &input[self.key_start..];
        let max_scan = tail.len().min(MAX_DYNAMIC_KEY_LEN + 1);
        let mut key_len = 0usize;
        while key_len < max_scan && tail[key_len] != b'/' {
            if !ROUTE_KEY_BYTES.contains(tail[key_len]) {
                return None;
            }
            key_len += 1;
        }
        if key_len == 0 || key_len >= max_scan || tail[key_len] != b'/' {
            return None;
        }
        let suffix = &self.bytes[self.key_end..self.length];
        let input_suffix_start = self.key_start + key_len;
        let rest = input.get(input_suffix_start..)?;
        if !rest.starts_with(suffix) {
            return None;
        }
        let input_path_end = input_suffix_start + (self.path_end - self.key_end);
        let input_header_end = input_suffix_start + suffix.len();
        Some(RequestHead {
            method: "POST",
            path: std::str::from_utf8(&input[POST_PREFIX.len()..input_path_end]).ok()?,
            header_end: input_header_end,
            body_len: self.body_len,
            close_conn: false,
            authorization: None,
        })
    }
}

#[inline]
fn find_header_end(scan: &[u8]) -> Option<usize> {
    let mut i = 3;
    while i < scan.len() {
        if scan[i] == b'\n' {
            if scan[i - 1] == b'\r' && scan[i - 2] == b'\n' && scan[i - 3] == b'\r' {
                return Some(i + 1);
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

pub(super) fn parse_request_head<'a>(
    input: &'a [u8],
    address: Option<SocketAddr>,
    cache: &mut Option<PostHead>,
) -> Result<Option<RequestHead<'a>>, HeadError> {
    parse_request_head_with_limit(input, address, cache, MAX_HTTP_BODY_BYTES)
}

pub(super) fn parse_request_head_with_limit<'a>(
    input: &'a [u8],
    address: Option<SocketAddr>,
    cache: &mut Option<PostHead>,
    max_body_bytes: usize,
) -> Result<Option<RequestHead<'a>>, HeadError> {
    use HeadError::{BadRequest, Forbidden, UnsupportedMediaType};

    if let Some(head) = cache
        .as_ref()
        .and_then(|cached| cached.lookup(address?, input))
    {
        return Ok(Some(head));
    }
    let scan = &input[..input.len().min(MAX_HTTP_HEADERS_BYTES)];
    let Some(header_end) = find_header_end(scan) else {
        return if input.len() >= MAX_HTTP_HEADERS_BYTES {
            Err(BadRequest("HTTP headers exceed 8 KiB"))
        } else {
            Ok(None)
        };
    };
    let head = std::str::from_utf8(&input[..header_end])
        .map_err(|_| BadRequest("invalid UTF-8 HTTP headers"))?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BadRequest("malformed HTTP request line"));
    };
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(BadRequest("malformed HTTP request line"));
    }
    let headers =
        scan_http_request_headers_with_limit(lines, version == "HTTP/1.0", max_body_bytes)
            .map_err(BadRequest)?;
    let address = address.ok_or(BadRequest("missing local socket address"))?;
    headers.validate_host(version, address).map_err(Forbidden)?;
    headers.validate_origin().map_err(Forbidden)?;
    if method == "POST" {
        headers
            .validate_rpc_content_type()
            .map_err(UnsupportedMediaType)?;
        PostHead::remember(cache, address, head, target, &headers);
    }
    Ok(Some(RequestHead {
        method,
        path: target.split_once('?').map_or(target, |(path, _)| path),
        header_end,
        body_len: headers.content_length,
        close_conn: headers.close_conn,
        authorization: headers.authorization,
    }))
}

pub(super) fn write_http_response(
    writer: &mut impl Write,
    status: u16,
    reason: &str,
    body: &[u8],
    close: bool,
) -> std::io::Result<()> {
    write_http_head(writer, status, reason, body.len(), close)?;
    writer.write_all(body)?;
    writer.flush()
}

pub(super) fn write_http_head(
    writer: &mut impl Write,
    status: u16,
    reason: &str,
    length: usize,
    close: bool,
) -> std::io::Result<()> {
    if status == 200 && !close {
        const PREFIX: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ";
        const SUFFIX: &[u8] = b"\r\nConnection: keep-alive\r\n\r\n";
        let mut buf = [0u8; PREFIX.len() + 20 + SUFFIX.len()];
        buf[..PREFIX.len()].copy_from_slice(PREFIX);
        let mut pos = PREFIX.len();
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        let mut n = length;
        loop {
            i -= 1;
            tmp[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        let digits = &tmp[i..];
        buf[pos..pos + digits.len()].copy_from_slice(digits);
        pos += digits.len();
        buf[pos..pos + SUFFIX.len()].copy_from_slice(SUFFIX);
        pos += SUFFIX.len();
        return writer.write_all(&buf[..pos]);
    }
    let conn = if close { "close" } else { "keep-alive" };
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: {conn}\r\n\r\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "POST /get HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n";

    #[test]
    fn cached_post_requires_the_same_socket_address_and_complete_head() {
        let address = "127.0.0.1:8080".parse().unwrap();
        let mut cache = None;
        let request = format!("{HEAD}[]{HEAD}xx");
        let parsed = parse_request_head(request.as_bytes(), Some(address), &mut cache)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.header_end, HEAD.len());
        let cached = cache.as_ref().unwrap();
        let hit = cached
            .lookup(
                address,
                &request.as_bytes()[parsed.header_end + parsed.body_len..],
            )
            .unwrap();
        assert_eq!(
            (hit.path, hit.header_end, hit.body_len),
            ("/get", HEAD.len(), 2)
        );
        for offset in 0..HEAD.len() {
            let mut changed = HEAD.as_bytes().to_vec();
            changed[offset] ^= 1;
            assert!(cached.lookup(address, &changed).is_none());
        }
        for end in 0..HEAD.len() {
            assert!(
                parse_request_head(&HEAD.as_bytes()[..end], Some(address), &mut cache)
                    .unwrap()
                    .is_none()
            );
        }
        for other in ["127.0.0.1:8081", "127.0.0.2:8080"] {
            assert!(matches!(
                parse_request_head(HEAD.as_bytes(), Some(other.parse().unwrap()), &mut cache),
                Err(HeadError::Forbidden(_))
            ));
        }
        let changed = HEAD
            .replace("/get", "/inc")
            .replace("Length: 2", "Length: 3");
        let parsed = parse_request_head(changed.as_bytes(), Some(address), &mut cache)
            .unwrap()
            .unwrap();
        assert_eq!((parsed.path, parsed.body_len), ("/inc", 3));
        let invalid = changed.replace("application/json", "text/plain");
        assert!(matches!(
            parse_request_head(invalid.as_bytes(), Some(address), &mut cache),
            Err(HeadError::UnsupportedMediaType(_))
        ));
    }

    #[test]
    fn cached_post_excludes_credentials_extensions_queries_and_close() {
        let address = Some("127.0.0.1:8080".parse().unwrap());
        for head in [
            HEAD.replace("/get", "/get?key=value"),
            HEAD.replace("Host:", "Cookie: session=abc\r\nHost:"),
            HEAD.replace("Host:", "Authorization: Bearer abc\r\nHost:"),
            HEAD.replace("Host:", "Origin: http://127.0.0.1:8080\r\nHost:"),
            HEAD.replace("Host:", "X-Extra: value\r\nHost:"),
            HEAD.replace("Host:", "Connection: close\r\nHost:"),
            HEAD.replace(
                "Host:",
                &format!("Accept: {}\r\nHost:", "x".repeat(POST_HEAD_LIMIT)),
            ),
        ] {
            let mut cache = None;
            assert!(
                parse_request_head(head.as_bytes(), address, &mut cache)
                    .unwrap()
                    .is_some()
            );
            assert!(cache.is_none());
        }
    }

    #[test]
    fn scan_http_request_headers_rejects_smuggling_vectors() {
        let scan = |lines: &[&str]| {
            scan_http_request_headers(lines.iter().copied(), false)
                .map(|headers| (headers.content_length, headers.close_conn))
        };

        // Happy paths.
        assert_eq!(scan(&["Content-Length: 5"]), Ok((5, false)));
        assert_eq!(scan(&[]), Ok((0, false)));
        assert_eq!(scan(&["Host: example", "X-Foo: bar"]), Ok((0, false)));
        assert_eq!(scan(&["Connection: close"]), Ok((0, true)));
        assert_eq!(scan(&["Connection: close, keep-alive"]), Ok((0, true)));
        assert_eq!(
            scan(&["Connection: close", "Connection: keep-alive"]),
            Ok((0, true))
        );
        assert_eq!(
            scan_http_request_headers(["Connection: keep-alive"].iter().copied(), true)
                .map(|headers| (headers.content_length, headers.close_conn)),
            Ok((0, false))
        );

        // Duplicate Content-Length is rejected even when the values agree:
        // this server does not implement RFC 9112 list coalescing.
        assert_eq!(
            scan(&["Content-Length: 5", "Content-Length: 5"]),
            Err("duplicate Content-Length header")
        );
        assert_eq!(
            scan(&["Content-Length: 5", "Content-Length: 9"]),
            Err("duplicate Content-Length header")
        );

        // Whitespace or separators inside the field name must not bypass the
        // Transfer-Encoding rejection — a proxy normalizing such names would
        // desynchronize body framing otherwise.
        assert_eq!(
            scan(&["Transfer-Encoding : chunked"]),
            Err("invalid HTTP header field name")
        );
        assert_eq!(
            scan(&["Transfer Encoding: chunked"]),
            Err("invalid HTTP header field name")
        );
        assert_eq!(
            scan(&["Transfer-Encoding: chunked"]),
            Err("chunked Transfer-Encoding is not supported; use Content-Length")
        );

        // Malformed lines and invalid/oversized lengths stay rejected.
        assert_eq!(scan(&["no-colon-here"]), Err("malformed HTTP header"));
        assert_eq!(
            scan(&["Content-Length: abc"]),
            Err("invalid or oversized Content-Length")
        );
        for invalid in ["", "+5", "-0", "5.0", "５"] {
            assert_eq!(
                scan(&[&format!("Content-Length: {invalid}")]),
                Err("invalid or oversized Content-Length"),
                "accepted invalid length {invalid:?}"
            );
        }
        assert_eq!(
            scan(&["Content-Length: 99999999"]),
            Err("invalid or oversized Content-Length")
        );
    }

    #[test]
    fn browser_request_guard_checks_host_origin_and_json_content_type() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let check = |host: &str, origin: Option<&str>, content_type: Option<&str>| {
            let mut lines = vec![format!("Host: {host}")];
            if let Some(origin) = origin {
                lines.push(format!("Origin: {origin}"));
            }
            if let Some(content_type) = content_type {
                lines.push(format!("Content-Type: {content_type}"));
            }
            let headers = scan_http_request_headers(lines.iter().map(String::as_str), false)
                .expect("valid header syntax");
            headers.validate_host("HTTP/1.1", addr)?;
            headers.validate_origin()?;
            headers.validate_rpc_content_type()
        };

        assert_eq!(
            check(
                "localhost:8080",
                Some("http://localhost:8080"),
                Some("application/json; charset=utf-8")
            ),
            Ok(())
        );
        assert_eq!(
            check(
                "127.0.0.1:8080",
                Some("http://127.0.0.1:8080"),
                Some("Application/JSON")
            ),
            Ok(())
        );
        assert_eq!(
            check("attacker.example", None, Some("application/json")),
            Err("Host is not allowed for this server")
        );
        assert_eq!(
            check("localhost:9090", None, Some("application/json")),
            Err("Host port does not match the listening socket")
        );
        assert_eq!(
            check(
                "localhost:8080",
                Some("http://attacker.example"),
                Some("application/json")
            ),
            Err("cross-site Origin is not allowed")
        );
        assert_eq!(
            check("localhost:8080", Some("null"), Some("application/json")),
            Err("invalid Origin header")
        );
        assert_eq!(
            check("localhost:8080", None, Some("text/plain")),
            Err("Content-Type must be application/json")
        );
        assert_eq!(
            check("localhost:8080", None, None),
            Err("Content-Type must be application/json")
        );

        let missing_host =
            scan_http_request_headers(["Content-Length: 0"].iter().copied(), false).unwrap();
        assert_eq!(
            missing_host.validate_host("HTTP/1.1", addr),
            Err("missing Host header")
        );
        assert!(
            scan_http_request_headers(["Content-Length: 0"].iter().copied(), false)
                .unwrap()
                .validate_host("HTTP/1.0", addr)
                .is_ok()
        );
    }

    #[test]
    fn write_http_response_formats_json_correctly() {
        let mut json_out = Vec::new();
        write_http_response(&mut json_out, 200, "OK", b"{\"ok\":true}\n", false).unwrap();
        let json_str = String::from_utf8(json_out).unwrap();
        assert!(json_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(json_str.contains("Content-Type: application/json\r\n"));
        assert!(json_str.contains("Content-Length: 12\r\n"));
        assert!(json_str.contains("Connection: keep-alive\r\n"));
        assert!(json_str.ends_with("\r\n\r\n{\"ok\":true}\n"));
    }

    #[test]
    fn cached_post_template_matches_varying_dynamic_route_keys() {
        let address: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut cache = None;
        let first = "POST /route/42/inc HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]";
        let parsed = parse_request_head(first.as_bytes(), Some(address), &mut cache)
            .unwrap()
            .unwrap();
        assert_eq!((parsed.path, parsed.body_len), ("/route/42/inc", 2));
        let cached = cache.as_ref().unwrap();

        // Different key length (longer and shorter, including negative keys).
        for key in ["7", "99999999", "-12"] {
            let next = format!(
                "POST /route/{key}/inc HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]"
            );
            let hit = cached.lookup(address, next.as_bytes()).unwrap();
            assert_eq!(hit.path, format!("/route/{key}/inc"));
            assert_eq!(hit.header_end, next.len() - 2);
            assert_eq!(hit.body_len, 2);
        }

        // Different action, different header, or invalid key misses the template.
        for miss in [
            "POST /route/42/get HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]",
            "POST /route/abc/inc HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]",
            "POST /route//inc HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]",
            "POST /route/42/inc HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: 3\r\n\r\n[1]",
        ] {
            assert!(
                cached.lookup(address, miss.as_bytes()).is_none(),
                "unexpected hit for {miss:?}"
            );
        }
    }
}

use super::{
    CLOSE, HostcallError, IoBuf, IoBufLimits, MAX_READ_CHUNK, OPEN_WRITE, READ, READ_CHUNK, REUSE,
    ResourceAccount, SharedBytes, TLS_CONNECT, TLS_REUSE, TLS_UPGRADE, WRITE_ONLY, failed,
};

pub(super) const OPEN_WRITE_FLAG_SECURE: u8 = 1 << 0;
pub(super) const OPEN_WRITE_FLAG_REUSE: u8 = 1 << 1;
const OPEN_WRITE_ALLOWED_FLAGS: u8 = OPEN_WRITE_FLAG_SECURE | OPEN_WRITE_FLAG_REUSE;

pub(super) enum TcpOperation {
    Close,
    Read {
        cap: usize,
    },
    WriteAndRead {
        endpoint: String,
        secure: bool,
        reuse: bool,
    },
    WriteOnly,
    OpenWrite {
        endpoint: String,
        secure: bool,
        reuse: bool,
    },
    TlsUpgrade,
}

fn parse_endpoint_and_body(
    account: &ResourceAccount,
    payload: &[u8],
    shared: Option<SharedBytes>,
    len_offset: usize,
) -> Result<(String, Option<IoBuf>), HostcallError> {
    let addr_offset = len_offset + 8;
    let length = payload
        .get(len_offset..addr_offset)
        .ok_or_else(|| failed("missing TCP address"))?;
    let length = u64::from_be_bytes(length.try_into().map_err(failed)?);
    if !(3..=320).contains(&length) {
        return Err(failed("invalid TCP address length"));
    }
    let end = addr_offset + length as usize;
    let endpoint = std::str::from_utf8(
        payload
            .get(addr_offset..end)
            .ok_or_else(|| failed("truncated TCP address"))?,
    )
    .map_err(failed)?
    .to_owned();
    let body = &payload[end..];
    let buf = IoBuf::from_wire_body(account, body, shared, end, IoBufLimits::for_hostcall())?;
    Ok((endpoint, buf))
}

pub(super) fn parse_read_cap(rest: &[u8]) -> Result<usize, HostcallError> {
    match rest {
        [] => Ok(READ_CHUNK),
        [a, b, c, d] => {
            let cap = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
            if !(1..=MAX_READ_CHUNK).contains(&cap) {
                return Err(failed("invalid TCP READ cap"));
            }
            Ok(cap)
        }
        _ => Err(failed("invalid TCP READ payload")),
    }
}

pub(super) fn parse_wire_operation(
    account: &ResourceAccount,
    payload: &[u8],
    shared: Option<SharedBytes>,
) -> Result<(TcpOperation, Option<IoBuf>), HostcallError> {
    let op_byte = *payload
        .get(1)
        .ok_or_else(|| failed("missing TCP operation"))?;
    match op_byte {
        CLOSE => Ok((TcpOperation::Close, None)),
        READ => {
            let cap = parse_read_cap(&payload[2..])?;
            Ok((TcpOperation::Read { cap }, None))
        }
        TLS_UPGRADE => {
            if payload.len() != 2 {
                return Err(failed("invalid TCP TLS_UPGRADE payload"));
            }
            Ok((TcpOperation::TlsUpgrade, None))
        }
        WRITE_ONLY => {
            let body = &payload[2..];
            let buf = IoBuf::from_wire_body(account, body, shared, 2, IoBufLimits::for_hostcall())?;
            Ok((TcpOperation::WriteOnly, buf))
        }
        OPEN_WRITE => {
            let flags = *payload
                .get(2)
                .ok_or_else(|| failed("missing TCP OPEN_WRITE flags"))?;
            if (flags & !OPEN_WRITE_ALLOWED_FLAGS) != 0 {
                return Err(failed("invalid TCP OPEN_WRITE flags"));
            }
            let (endpoint, buf) = parse_endpoint_and_body(account, payload, shared, 3)?;
            Ok((
                TcpOperation::OpenWrite {
                    endpoint,
                    secure: (flags & OPEN_WRITE_FLAG_SECURE) != 0,
                    reuse: (flags & OPEN_WRITE_FLAG_REUSE) != 0,
                },
                buf,
            ))
        }
        operation => {
            let (endpoint, buf) = parse_endpoint_and_body(account, payload, shared, 2)?;
            let secure = matches!(operation, TLS_CONNECT | TLS_REUSE);
            let reuse = matches!(operation, REUSE | TLS_REUSE);
            Ok((
                TcpOperation::WriteAndRead {
                    endpoint,
                    secure,
                    reuse,
                },
                buf,
            ))
        }
    }
}

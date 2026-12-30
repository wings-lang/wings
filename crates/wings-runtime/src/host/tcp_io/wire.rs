use super::{
    CLOSE, HostcallError, IoBuf, IoBufLimits, READ, REUSE, ResourceAccount, SharedBytes,
    TLS_CONNECT, TLS_REUSE, failed,
};

pub(super) enum TcpOperation {
    Close,
    Read,
    Write {
        endpoint: String,
        secure: bool,
        reuse: bool,
    },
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
        READ => Ok((TcpOperation::Read, None)),
        operation => {
            let length = payload
                .get(2..10)
                .ok_or_else(|| failed("missing TCP address"))?;
            let length = u64::from_be_bytes(length.try_into().map_err(failed)?);
            if !(3..=320).contains(&length) {
                return Err(failed("invalid TCP address length"));
            }
            let end = 10 + length as usize;
            let endpoint = std::str::from_utf8(
                payload
                    .get(10..end)
                    .ok_or_else(|| failed("truncated TCP address"))?,
            )
            .map_err(failed)?
            .to_owned();
            let secure = matches!(operation, TLS_CONNECT | TLS_REUSE);
            let reuse = matches!(operation, REUSE | TLS_REUSE);
            let body = &payload[end..];
            let buf =
                IoBuf::from_wire_body(account, body, shared, end, IoBufLimits::for_hostcall())?;
            Ok((
                TcpOperation::Write {
                    endpoint,
                    secure,
                    reuse,
                },
                buf,
            ))
        }
    }
}

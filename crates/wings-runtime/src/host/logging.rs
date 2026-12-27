use std::io::Write;

use crate::{AsyncHostCapability, HostcallContext, HostcallError, HostcallResponse, Resources};

pub const LOG_CAPABILITY: &str = "log.json";
const MAX_LOG_BYTES: usize = 4096;

pub struct LogCapability;

fn validate(payload: &[u8]) -> Result<(), HostcallError> {
    if payload.len() > MAX_LOG_BYTES {
        return Err(HostcallError::PayloadTooLarge);
    }
    let invalid = || HostcallError::ExecutionFailed("expected a single-line JSON object".into());
    if payload.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
        return Err(invalid());
    }
    let value: &serde_json::value::RawValue =
        serde_json::from_slice(payload).map_err(|_| invalid())?;
    if !value.get().starts_with('{') {
        return Err(invalid());
    }
    Ok(())
}

fn write_record(
    context: &HostcallContext<'_>,
    payload: &[u8],
    writer: &mut impl Write,
) -> Result<HostcallResponse, HostcallError> {
    context.check_control()?;
    if payload.len() > MAX_LOG_BYTES {
        return Err(HostcallError::PayloadTooLarge);
    }
    let _scratch = context
        .account
        .reserve(Resources {
            bytes: (MAX_LOG_BYTES * 2) as u64,
            ..Resources::default()
        })
        .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
    validate(payload)?;
    let mut line = [0; MAX_LOG_BYTES + 1];
    line[..payload.len()].copy_from_slice(payload);
    line[payload.len()] = b'\n';
    context.check_control()?;
    writer
        .write_all(&line[..=payload.len()])
        .map_err(|error| HostcallError::ExecutionFailed(error.to_string()))?;
    context.respond(&[])
}

impl AsyncHostCapability for LogCapability {
    fn name(&self) -> &str {
        LOG_CAPABILITY
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let mut writer = std::io::stderr().lock();
        write_record(context, payload, &mut writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancellationToken, ResourceAccount};
    use std::time::{Duration, Instant};

    fn new_account(bytes: u64) -> ResourceAccount {
        let limits = Resources {
            bytes,
            ..Resources::default()
        };
        ResourceAccount::runtime(limits)
            .tenant(limits)
            .unwrap()
            .process(limits)
            .unwrap()
    }

    fn context<'a>(
        account: &'a ResourceAccount,
        token: &'a CancellationToken,
    ) -> HostcallContext<'a> {
        HostcallContext {
            account,
            cancellation: token,
            deadline: Instant::now() + Duration::from_secs(5),
            max_response_bytes: 1024,
        }
    }

    #[test]
    fn logs_require_one_bounded_json_object() {
        validate(br#"{"message":"line\nnext","fields":{"count":2}}"#).unwrap();
        for input in ["null", "[]", "{", "{}{}", "{}\n{}", "{\r}", "{\"x\":}"] {
            assert!(validate(input.as_bytes()).is_err());
        }
        let limit = format!("{{{}}}", " ".repeat(MAX_LOG_BYTES - 2));
        validate(limit.as_bytes()).unwrap();
        assert_eq!(
            validate((limit + " ").as_bytes()),
            Err(HostcallError::PayloadTooLarge)
        );
    }

    #[test]
    fn log_capability_executes_a_bounded_json_object() {
        assert_eq!(LogCapability.name(), LOG_CAPABILITY);
        let account = new_account(1 << 20);
        let token = CancellationToken::default();
        let ctx = context(&account, &token);
        let reply = LogCapability
            .execute(&ctx, br#"{"message":"hello"}"#)
            .unwrap();
        assert!(reply.as_slice().is_empty());
        drop(reply);
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn log_capability_rejects_oversize_invalid_and_exhausted_payloads() {
        let account = new_account(1 << 20);
        let token = CancellationToken::default();
        let ctx = context(&account, &token);
        assert_eq!(
            LogCapability
                .execute(&ctx, &vec![b' '; MAX_LOG_BYTES + 1])
                .err(),
            Some(HostcallError::PayloadTooLarge)
        );
        assert!(matches!(
            LogCapability.execute(&ctx, b"null"),
            Err(HostcallError::ExecutionFailed(_))
        ));
        let tiny = new_account(1);
        let ctx = context(&tiny, &token);
        assert!(matches!(
            LogCapability.execute(&ctx, br#"{"ok":true}"#),
            Err(HostcallError::ResourceExhausted(_))
        ));
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn log_capability_honours_cancellation_and_deadline() {
        let account = new_account(1 << 20);
        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let ctx = context(&account, &cancelled);
        assert_eq!(
            LogCapability.execute(&ctx, b"{}").err(),
            Some(HostcallError::Cancelled)
        );
        let token = CancellationToken::default();
        let expired = HostcallContext {
            account: &account,
            cancellation: &token,
            deadline: Instant::now() - Duration::from_secs(1),
            max_response_bytes: 1024,
        };
        assert_eq!(
            LogCapability.execute(&expired, b"{}").err(),
            Some(HostcallError::Timeout)
        );
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn log_capability_appends_single_newline_rejects_trailing_newline_and_propagates_write_errors()
    {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pipe closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let account = new_account(1 << 20);
        let token = CancellationToken::default();
        let ctx = context(&account, &token);
        let mut out = Vec::new();
        let reply = write_record(&ctx, br#"{"level":"info","msg":"a\nb"}"#, &mut out).unwrap();
        assert!(reply.as_slice().is_empty());
        assert_eq!(out, b"{\"level\":\"info\",\"msg\":\"a\\nb\"}\n");
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 1);

        // Boundary size: exactly MAX_LOG_BYTES succeeds and emits MAX_LOG_BYTES + 1 bytes.
        let max_payload = format!("{{{}}}", " ".repeat(MAX_LOG_BYTES - 2));
        out.clear();
        write_record(&ctx, max_payload.as_bytes(), &mut out).unwrap();
        assert_eq!(out.len(), MAX_LOG_BYTES + 1);
        assert_eq!(out.last(), Some(&b'\n'));

        // Trailing newline is rejected without writing.
        out.clear();
        assert!(matches!(
            write_record(&ctx, b"{}\n", &mut out),
            Err(HostcallError::ExecutionFailed(_))
        ));
        assert!(out.is_empty());

        // Write failure returns ExecutionFailed and refunds reservation.
        assert!(matches!(
            write_record(&ctx, b"{}", &mut FailingWriter),
            Err(HostcallError::ExecutionFailed(msg)) if msg.contains("pipe closed")
        ));
        drop(reply);
        assert_eq!(account.used(), Resources::default());
    }
}

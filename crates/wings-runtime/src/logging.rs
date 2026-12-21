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

impl AsyncHostCapability for LogCapability {
    fn name(&self) -> &str {
        LOG_CAPABILITY
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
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
            .map_err(HostcallError::ResourceExhausted)?;
        validate(payload)?;
        let mut line = [0; MAX_LOG_BYTES + 1];
        line[..payload.len()].copy_from_slice(payload);
        line[payload.len()] = b'\n';
        let mut writer = std::io::stderr().lock();
        context.check_control()?;
        writer
            .write_all(&line[..=payload.len()])
            .map_err(|error| HostcallError::ExecutionFailed(error.to_string()))?;
        context.respond(&[])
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
}

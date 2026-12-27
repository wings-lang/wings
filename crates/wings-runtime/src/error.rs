use std::fmt;

use crate::{ResourceDimension, ResourceExhaustion, ResourceLevel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    ResourceExhausted(ResourceExhaustion),
    RequestTableFull,
    SchedulerClosed,
    SchedulerDraining,
    WorkerIndexOutOfRange,
    StackPoolExhausted,
    StackPoolUnbound,
    ProcessFailed,
    HeapCapacityExhausted,
    StalePid,
    ForeignPid,
    UnknownHandler,
    InvalidHandler,
    InvalidCapability,
    InvalidArguments(&'static str),
    ArgumentCountMismatch,
    ScalarArgumentMismatch,
    ReferencePayloadMismatch,
    ByteBufferTooLarge,
    OneWayHandlerRequired,
    RequestDeadlineOverflow,
    SupervisorCapacityExhausted,
    StaleSupervisorChild,
    TimerFailure,
    StackSizeOverflow,
    RequestTimedOut,
    RequestCancelled,
    RequestAlreadyConsumed,
    ManagedHandlerFailed,
    Other(&'static str),
}

impl RuntimeError {
    pub fn is_backpressure(message: &str) -> bool {
        message == Self::RequestTableFull.as_str()
            || Self::parse_resource_exhausted_level(message).is_some()
    }

    pub fn is_resource_exhausted_at(message: &str, level: ResourceLevel) -> bool {
        Self::parse_resource_exhausted_level(message) == Some(level)
    }

    pub fn parse_resource_exhausted_level(message: &str) -> Option<ResourceLevel> {
        let rest = message.strip_prefix("resource_exhausted at ")?;
        if rest.starts_with("Runtime account") {
            Some(ResourceLevel::Runtime)
        } else if rest.starts_with("Tenant account") {
            Some(ResourceLevel::Tenant)
        } else if rest.starts_with("Process account") {
            Some(ResourceLevel::Process)
        } else {
            None
        }
    }

    pub fn parse_resource_exhausted(
        message: &str,
    ) -> Option<(ResourceLevel, Option<ResourceDimension>)> {
        let level = Self::parse_resource_exhausted_level(message)?;
        let dim = message
            .split_once('(')
            .and_then(|(_, tail)| tail.split_once(':'))
            .and_then(|(name, _)| match name.trim() {
                "bytes" => Some(ResourceDimension::Bytes),
                "processes" => Some(ResourceDimension::Processes),
                "messages" => Some(ResourceDimension::Messages),
                "requests" => Some(ResourceDimension::Requests),
                _ => None,
            });
        Some((level, dim))
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::ResourceExhausted(_) => "resource_exhausted",
            Self::RequestTableFull => "request_table_full",
            Self::SchedulerClosed => "scheduler_closed",
            Self::SchedulerDraining => "scheduler_draining",
            Self::WorkerIndexOutOfRange => "worker_index_out_of_range",
            Self::StackPoolExhausted => "stack_pool_exhausted",
            Self::StackPoolUnbound => "stack_pool_unbound",
            Self::ProcessFailed => "process_failed",
            Self::HeapCapacityExhausted => "heap_capacity_exhausted",
            Self::StalePid => "stale_pid",
            Self::ForeignPid => "foreign_pid",
            Self::UnknownHandler => "unknown_handler",
            Self::InvalidHandler => "invalid_handler",
            Self::InvalidCapability => "invalid_capability",
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::ArgumentCountMismatch => "argument_count_mismatch",
            Self::ScalarArgumentMismatch => "scalar_argument_mismatch",
            Self::ReferencePayloadMismatch => "reference_payload_mismatch",
            Self::ByteBufferTooLarge => "byte_buffer_too_large",
            Self::OneWayHandlerRequired => "one_way_handler_required",
            Self::RequestDeadlineOverflow => "request_deadline_overflow",
            Self::SupervisorCapacityExhausted => "supervisor_capacity_exhausted",
            Self::StaleSupervisorChild => "stale_supervisor_child",
            Self::TimerFailure => "timer_failure",
            Self::StackSizeOverflow => "stack_size_overflow",
            Self::RequestTimedOut => "request_timed_out",
            Self::RequestCancelled => "request_cancelled",
            Self::RequestAlreadyConsumed => "request_already_consumed",
            Self::ManagedHandlerFailed => "managed_handler_failed",
            Self::Other(_) => "runtime_error",
        }
    }

    pub const fn hint(self) -> Option<&'static str> {
        match self {
            Self::ResourceExhausted(detail) => Some(detail.hint()),
            Self::RequestTableFull => {
                Some("reduce concurrent in-flight asks or shorten request timeouts")
            }
            Self::SchedulerDraining => {
                Some("scheduler is draining; stop sending new work until restart")
            }
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResourceExhausted(ResourceExhaustion {
                level: ResourceLevel::Runtime,
                ..
            }) => "resource_exhausted at Runtime account",
            Self::ResourceExhausted(ResourceExhaustion {
                level: ResourceLevel::Tenant,
                ..
            }) => "resource_exhausted at Tenant account",
            Self::ResourceExhausted(ResourceExhaustion {
                level: ResourceLevel::Process,
                ..
            }) => "resource_exhausted at Process account",
            Self::RequestTableFull => "request_table_full",
            Self::SchedulerClosed => "scheduler is closed",
            Self::SchedulerDraining => "scheduler is draining",
            Self::WorkerIndexOutOfRange => "scheduler worker index out of range",
            Self::StackPoolExhausted => "execution stack pool exhausted",
            Self::StackPoolUnbound => "accounted stack pool must be bound to a process",
            Self::ProcessFailed => "scalar process has failed and must be restarted",
            Self::HeapCapacityExhausted => "record heap capacity exhausted",
            Self::StalePid => "stale scheduler Pid",
            Self::ForeignPid => "Pid belongs to another scheduler",
            Self::UnknownHandler => "unknown handler",
            Self::InvalidHandler => "invalid handler",
            Self::InvalidCapability => "invalid capability",
            Self::InvalidArguments(msg) => msg,
            Self::ArgumentCountMismatch => "handler argument count mismatch",
            Self::ScalarArgumentMismatch => "scalar argument mismatch",
            Self::ReferencePayloadMismatch => "reference payload mismatch",
            Self::ByteBufferTooLarge => "byte buffer exceeds 65536 bytes",
            Self::OneWayHandlerRequired => "send requires a one-way handler",
            Self::RequestDeadlineOverflow => "request deadline overflow",
            Self::SupervisorCapacityExhausted => "supervisor child capacity exhausted",
            Self::StaleSupervisorChild => "stale or foreign scheduler child ID",
            Self::TimerFailure => "scheduler timer failure",
            Self::StackSizeOverflow => "stack size overflow",
            Self::RequestTimedOut => "request timed out",
            Self::RequestCancelled => "request cancelled",
            Self::RequestAlreadyConsumed => "ingress request result has already been consumed",
            Self::ManagedHandlerFailed => "managed actor handler failed",
            Self::Other(msg) => msg,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResourceExhausted(detail) => fmt::Display::fmt(detail, f),
            other => f.write_str(other.as_str()),
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<RuntimeError> for String {
    fn from(err: RuntimeError) -> Self {
        err.to_string()
    }
}

pub(crate) fn check_status(status: u32) -> Result<(), String> {
    use wings_abi::*;
    match status {
        STATUS_OK => Ok(()),
        STATUS_OVERFLOW => Err("managed integer overflow".into()),
        STATUS_DIVISION_BY_ZERO => Err("managed division by zero".into()),
        STATUS_CANCELLED => Err("managed execution cancelled".into()),
        STATUS_BUDGET_EXHAUSTED => Err("managed execution step budget exhausted".into()),
        STATUS_INVALID_CONTROL => Err("managed execution requires a valid yield callback".into()),
        STATUS_STACK_EXHAUSTED => Err("managed execution stack exhausted".into()),
        STATUS_HEAP_EXHAUSTED => Err("managed record heap exhausted".into()),
        STATUS_INVALID_ROOT => Err("managed invalid record reference or shadow roots".into()),
        STATUS_REPLY_REJECTED => Err(
            "managed reply exceeds 64 nodes/integers or 65536 bytes, or its schema is invalid"
                .into(),
        ),
        STATUS_EMPTY_LIST => Err("managed empty IntList access".into()),
        STATUS_INVALID_BYTES => Err("managed invalid byte buffer length, value or index".into()),
        STATUS_INVALID_STRING => Err("managed invalid UTF-8 string or string length".into()),
        STATUS_INVALID_STRING_INDEX => Err("managed string index or slice is out of bounds".into()),
        STATUS_SEND_REJECTED => Err("managed send rejected by identity or quota".into()),
        STATUS_SPAWN_REJECTED => {
            Err("managed spawn rejected by capacity, initialization or quota".into())
        }
        STATUS_REQUEST_REJECTED => {
            Err("managed request rejected by protocol, capacity, identity or quota".into())
        }
        STATUS_HOSTCALL_REJECTED => {
            Err("managed hostcall rejected by capability, timeout, payload or quota".into())
        }
        STATUS_FAILED => Err("managed failure".into()),
        _ => Err(format!("unknown scalar ABI status {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_error_variants_have_stable_messages_and_conversions() {
        let runtime_ex = ResourceExhaustion::new(
            ResourceLevel::Runtime,
            ResourceDimension::Bytes,
            128,
            64,
            Some(32),
        );
        let tenant_ex = ResourceExhaustion::new(
            ResourceLevel::Tenant,
            ResourceDimension::Messages,
            1,
            10,
            Some(10),
        );
        let process_ex = ResourceExhaustion::new(
            ResourceLevel::Process,
            ResourceDimension::Requests,
            1,
            4,
            None,
        );
        let resource_cases = [
            (
                RuntimeError::ResourceExhausted(runtime_ex),
                "resource_exhausted at Runtime account",
                "resource_exhausted at Runtime account (bytes: requested 128, used 32, limit 64)",
                (ResourceLevel::Runtime, Some(ResourceDimension::Bytes)),
            ),
            (
                RuntimeError::ResourceExhausted(tenant_ex),
                "resource_exhausted at Tenant account",
                "resource_exhausted at Tenant account (messages: requested 1, used 10, limit 10)",
                (ResourceLevel::Tenant, Some(ResourceDimension::Messages)),
            ),
            (
                RuntimeError::ResourceExhausted(process_ex),
                "resource_exhausted at Process account",
                "resource_exhausted at Process account (requests: requested 1, limit 4)",
                (ResourceLevel::Process, Some(ResourceDimension::Requests)),
            ),
        ];
        for (err, summary, rendered, parsed) in resource_cases {
            assert_eq!(err.as_str(), summary);
            assert_eq!(err.code(), "resource_exhausted");
            assert!(err.hint().is_some());
            assert_eq!(err.to_string(), rendered);
            let as_string: String = err.into();
            assert_eq!(as_string, rendered);
            assert!(RuntimeError::is_backpressure(&as_string));
            assert_eq!(
                RuntimeError::parse_resource_exhausted(&as_string),
                Some(parsed)
            );
        }

        let cases = [
            (RuntimeError::RequestTableFull, "request_table_full"),
            (RuntimeError::SchedulerClosed, "scheduler is closed"),
            (RuntimeError::SchedulerDraining, "scheduler is draining"),
            (
                RuntimeError::WorkerIndexOutOfRange,
                "scheduler worker index out of range",
            ),
            (
                RuntimeError::StackPoolExhausted,
                "execution stack pool exhausted",
            ),
            (
                RuntimeError::StackPoolUnbound,
                "accounted stack pool must be bound to a process",
            ),
            (
                RuntimeError::ProcessFailed,
                "scalar process has failed and must be restarted",
            ),
            (
                RuntimeError::HeapCapacityExhausted,
                "record heap capacity exhausted",
            ),
            (RuntimeError::StalePid, "stale scheduler Pid"),
            (RuntimeError::ForeignPid, "Pid belongs to another scheduler"),
            (RuntimeError::UnknownHandler, "unknown handler"),
            (RuntimeError::InvalidHandler, "invalid handler"),
            (RuntimeError::InvalidCapability, "invalid capability"),
            (RuntimeError::InvalidArguments("bad arg"), "bad arg"),
            (
                RuntimeError::ArgumentCountMismatch,
                "handler argument count mismatch",
            ),
            (
                RuntimeError::ScalarArgumentMismatch,
                "scalar argument mismatch",
            ),
            (
                RuntimeError::ReferencePayloadMismatch,
                "reference payload mismatch",
            ),
            (
                RuntimeError::ByteBufferTooLarge,
                "byte buffer exceeds 65536 bytes",
            ),
            (
                RuntimeError::OneWayHandlerRequired,
                "send requires a one-way handler",
            ),
            (
                RuntimeError::RequestDeadlineOverflow,
                "request deadline overflow",
            ),
            (
                RuntimeError::SupervisorCapacityExhausted,
                "supervisor child capacity exhausted",
            ),
            (
                RuntimeError::StaleSupervisorChild,
                "stale or foreign scheduler child ID",
            ),
            (RuntimeError::TimerFailure, "scheduler timer failure"),
            (RuntimeError::StackSizeOverflow, "stack size overflow"),
            (RuntimeError::RequestTimedOut, "request timed out"),
            (RuntimeError::RequestCancelled, "request cancelled"),
            (
                RuntimeError::RequestAlreadyConsumed,
                "ingress request result has already been consumed",
            ),
            (
                RuntimeError::ManagedHandlerFailed,
                "managed actor handler failed",
            ),
            (RuntimeError::Other("custom"), "custom"),
        ];

        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
            assert_eq!(err.to_string(), expected);
            let as_string: String = err.into();
            assert_eq!(as_string, expected);
            let dyn_err: &dyn std::error::Error = &err;
            assert_eq!(dyn_err.to_string(), expected);
        }
    }
}

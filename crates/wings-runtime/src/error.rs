mod limits;
pub use limits::{LimitDiagnostic, LimitKind, LimitStage};

use std::fmt;

use crate::{ResourceExhaustion, ResourceLevel};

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
    TimerCapacityExhausted,
    MonitorCapacityExhausted,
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
    pub const fn is_backpressure(self) -> bool {
        matches!(
            self,
            Self::RequestTableFull
                | Self::ResourceExhausted(_)
                | Self::TimerCapacityExhausted
                | Self::MonitorCapacityExhausted
        )
    }

    pub fn is_resource_exhausted_at(self, level: ResourceLevel) -> bool {
        matches!(self, Self::ResourceExhausted(detail) if detail.level == level)
    }

    pub const fn resource_exhaustion(self) -> Option<ResourceExhaustion> {
        match self {
            Self::ResourceExhausted(detail) => Some(detail),
            _ => None,
        }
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
            Self::TimerCapacityExhausted => "timer_capacity_exhausted",
            Self::MonitorCapacityExhausted => "monitor_capacity_exhausted",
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
            Self::ByteBufferTooLarge => "byte buffer exceeds 4 MiB",
            Self::OneWayHandlerRequired => "send requires a one-way handler",
            Self::RequestDeadlineOverflow => "request deadline overflow",
            Self::SupervisorCapacityExhausted => "supervisor child capacity exhausted",
            Self::TimerCapacityExhausted => "scheduler timer capacity exhausted",
            Self::MonitorCapacityExhausted => "scheduler monitor capacity exhausted",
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
        match err {
            RuntimeError::ResourceExhausted(detail) => detail.format_string(),
            other => other.as_str().to_owned(),
        }
    }
}

pub(crate) fn check_status(status: u32) -> Result<(), String> {
    use wings_abi::StatusCode;
    let Ok(code) = StatusCode::try_from(status) else {
        return Err(format!("unknown scalar ABI status {status}"));
    };
    match code {
        StatusCode::Ok => Ok(()),
        StatusCode::Overflow => Err("managed integer overflow".into()),
        StatusCode::DivisionByZero => Err("managed division by zero".into()),
        StatusCode::Cancelled => Err("managed execution cancelled".into()),
        StatusCode::BudgetExhausted => Err("managed execution step budget exhausted".into()),
        StatusCode::InvalidControl => {
            Err("managed execution requires a valid yield callback".into())
        }
        StatusCode::StackExhausted => Err("managed execution stack exhausted".into()),
        StatusCode::HeapExhausted => Err("managed record heap exhausted".into()),
        StatusCode::InvalidRoot => Err("managed invalid record reference or shadow roots".into()),
        StatusCode::ReplyRejected => {
            Err("managed reply rejected by message budget, schema or quota".into())
        }
        StatusCode::EmptyList => Err("managed empty IntList access".into()),
        StatusCode::InvalidBytes => {
            Err("managed invalid byte buffer length, value or index".into())
        }
        StatusCode::InvalidString => Err("managed invalid UTF-8 string or string length".into()),
        StatusCode::InvalidStringIndex => {
            Err("managed string index or slice is out of bounds".into())
        }
        StatusCode::SendRejected => Err("managed send rejected by identity or quota".into()),
        StatusCode::SpawnRejected => {
            Err("managed spawn rejected by capacity, initialization or quota".into())
        }
        StatusCode::RequestRejected => {
            Err("managed request rejected by protocol, capacity, identity or quota".into())
        }
        StatusCode::HostcallRejected => {
            Err("managed hostcall rejected by capability, timeout, payload or quota".into())
        }
        StatusCode::Failed => Err("managed failure".into()),
        StatusCode::Timeout => Err("managed execution timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResourceDimension;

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
            assert_eq!(as_string.capacity(), as_string.len());
            assert!(err.is_backpressure());
            assert!(err.is_resource_exhausted_at(parsed.0));
            assert_eq!(
                err.resource_exhaustion()
                    .map(|d| (d.level, Some(d.dimension))),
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
                "byte buffer exceeds 4 MiB",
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
                RuntimeError::TimerCapacityExhausted,
                "scheduler timer capacity exhausted",
            ),
            (
                RuntimeError::MonitorCapacityExhausted,
                "scheduler monitor capacity exhausted",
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

use std::fmt;

use crate::{ResourceDimension, ResourceExhaustion, ResourceLevel};

/// Execution phase in which a capacity or admission limit was exceeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitStage {
    LocalConstruct,
    Send,
    Receive,
    HostIo,
}

impl LimitStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalConstruct => "local_construct",
            Self::Send => "send",
            Self::Receive => "receive",
            Self::HostIo => "host_io",
        }
    }
}

/// Specific resource limit or admission gate that rejected an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    HeapSlots,
    AccountBytes(ResourceLevel),
    AccountMessages(ResourceLevel),
    AccountRequests(ResourceLevel),
    AccountProcesses(ResourceLevel),
    ValueBytes,
    JsonBytes,
    JsonDepth,
    MapEntries,
    MapBytes,
    MessageNodes,
    MessageBytes,
    MessageDepth,
    HostcallPayloadBytes,
    HttpBodyBytes,
}

impl LimitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HeapSlots => "heap_slots",
            Self::AccountBytes(ResourceLevel::Process) => "process_bytes",
            Self::AccountBytes(ResourceLevel::Tenant) => "tenant_bytes",
            Self::AccountBytes(ResourceLevel::Runtime) => "runtime_bytes",
            Self::AccountMessages(ResourceLevel::Process) => "process_messages",
            Self::AccountMessages(ResourceLevel::Tenant) => "tenant_messages",
            Self::AccountMessages(ResourceLevel::Runtime) => "runtime_messages",
            Self::AccountRequests(ResourceLevel::Process) => "process_requests",
            Self::AccountRequests(ResourceLevel::Tenant) => "tenant_requests",
            Self::AccountRequests(ResourceLevel::Runtime) => "runtime_requests",
            Self::AccountProcesses(ResourceLevel::Process) => "process_processes",
            Self::AccountProcesses(ResourceLevel::Tenant) => "tenant_processes",
            Self::AccountProcesses(ResourceLevel::Runtime) => "runtime_processes",
            Self::ValueBytes => "value_bytes",
            Self::JsonBytes => "json_bytes",
            Self::JsonDepth => "json_depth",
            Self::MapEntries => "map_entries",
            Self::MapBytes => "map_bytes",
            Self::MessageNodes => "message_nodes",
            Self::MessageBytes => "message_bytes",
            Self::MessageDepth => "message_depth",
            Self::HostcallPayloadBytes => "hostcall_payload_bytes",
            Self::HttpBodyBytes => "http_body_bytes",
        }
    }

    pub const fn from_account(level: ResourceLevel, dimension: ResourceDimension) -> Self {
        match dimension {
            ResourceDimension::Bytes => Self::AccountBytes(level),
            ResourceDimension::Messages => Self::AccountMessages(level),
            ResourceDimension::Requests => Self::AccountRequests(level),
            ResourceDimension::Processes => Self::AccountProcesses(level),
        }
    }
}

/// Structured capacity / admission limit failure attached to managed faults so
/// callers and fault logs see the exact operation, stage, limit kind,
/// requested amount, current usage (when applicable), and ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitDiagnostic {
    pub operation: &'static str,
    pub stage: LimitStage,
    pub kind: LimitKind,
    pub requested: u64,
    pub limit: u64,
    pub used: Option<u64>,
}

impl LimitDiagnostic {
    #[inline]
    pub const fn new(
        operation: &'static str,
        stage: LimitStage,
        kind: LimitKind,
        requested: u64,
        limit: u64,
        used: Option<u64>,
    ) -> Self {
        Self {
            operation,
            stage,
            kind,
            requested,
            limit,
            used,
        }
    }

    #[inline]
    pub const fn from_exhaustion(
        operation: &'static str,
        stage: LimitStage,
        detail: ResourceExhaustion,
    ) -> Self {
        Self {
            operation,
            stage,
            kind: LimitKind::from_account(detail.level, detail.dimension),
            requested: detail.requested,
            limit: detail.limit,
            used: detail.used,
        }
    }
}

impl fmt::Display for LimitDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.used {
            Some(used) => write!(
                f,
                "{} failed at {} stage: {} limit exceeded (requested {}, used {}, limit {})",
                self.operation,
                self.stage.as_str(),
                self.kind.as_str(),
                self.requested,
                used,
                self.limit,
            ),
            None => write!(
                f,
                "{} failed at {} stage: {} limit exceeded (requested {}, limit {})",
                self.operation,
                self.stage.as_str(),
                self.kind.as_str(),
                self.requested,
                self.limit,
            ),
        }
    }
}

use serde::Serialize;

#[derive(Serialize)]
pub(super) struct ErrorResponse<'msg> {
    pub(super) error: &'msg str,
}

#[derive(Serialize)]
pub(super) struct RpcErrorResponse<'msg> {
    pub(super) error: &'msg str,
    pub(super) code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) hint: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stage: Option<&'static str>,
}

#[derive(Debug)]
pub(super) enum RouteError {
    NotFound,
    BadRequest(String),
}

#[derive(Debug)]
pub(super) enum RpcError {
    UnknownHandler(String),
    TargetNotFound,
    BadRequest(String),
    Backpressure(wings_runtime::RuntimeError),
    RoutePressure(&'static str, wings_runtime::RuntimeError),
    Unavailable,
    TimedOut,
    Cancelled,
    HandlerFailed,
}

impl RpcError {
    pub(super) fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::UnknownHandler(_) | Self::TargetNotFound => (404, "Not Found"),
            Self::BadRequest(_) => (400, "Bad Request"),
            Self::Backpressure(_) | Self::RoutePressure(..) | Self::Unavailable => {
                (503, "Service Unavailable")
            }
            Self::TimedOut => (504, "Gateway Timeout"),
            Self::Cancelled | Self::HandlerFailed => (500, "Internal Server Error"),
        }
    }

    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::UnknownHandler(_) => "unknown_handler",
            Self::TargetNotFound => "not_found",
            Self::BadRequest(_) => "bad_request",
            Self::Backpressure(err) | Self::RoutePressure(_, err) => err.code(),
            Self::Unavailable => "actor_unavailable",
            Self::TimedOut => "request_timed_out",
            Self::Cancelled => "request_cancelled",
            Self::HandlerFailed => "managed_handler_failed",
        }
    }

    pub(super) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::Backpressure(err) | Self::RoutePressure(_, err) => err.hint(),
            _ => None,
        }
    }

    pub(super) fn stage(&self) -> Option<&'static str> {
        match self {
            Self::RoutePressure(stage, _) => Some(stage),
            _ => None,
        }
    }

    pub(super) fn message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::TargetNotFound => std::borrow::Cow::Borrowed("not_found"),
            Self::Unavailable => std::borrow::Cow::Borrowed("actor_unavailable"),
            Self::UnknownHandler(name) => {
                std::borrow::Cow::Owned(format!("unknown handler {name}"))
            }
            Self::BadRequest(msg) => std::borrow::Cow::Borrowed(msg),
            Self::Backpressure(err) | Self::RoutePressure(_, err) => {
                std::borrow::Cow::Borrowed(err.code())
            }
            Self::TimedOut => std::borrow::Cow::Borrowed("request timed out"),
            Self::Cancelled => std::borrow::Cow::Borrowed("request cancelled"),
            Self::HandlerFailed => std::borrow::Cow::Borrowed("managed actor handler failed"),
        }
    }

    pub(super) fn write_json(&self, out: &mut Vec<u8>) {
        let message = self.message();
        let response = RpcErrorResponse {
            error: &message,
            code: self.code(),
            hint: self.hint(),
            stage: self.stage(),
        };
        let _ = serde_json::to_writer(out, &response);
    }

    pub(super) fn at_route(self, stage: &'static str) -> Self {
        use wings_runtime::ResourceLevel;
        match self {
            Self::Backpressure(err) if err.is_resource_exhausted_at(ResourceLevel::Process) => {
                Self::RoutePressure(stage, err)
            }
            other => other,
        }
    }

    pub(super) fn from_dispatch_error(err: wings_runtime::RuntimeError) -> Self {
        use wings_runtime::RuntimeError;
        if err.is_backpressure() {
            Self::Backpressure(err)
        } else if matches!(
            err,
            RuntimeError::StalePid
                | RuntimeError::SchedulerClosed
                | RuntimeError::SchedulerDraining
        ) {
            Self::Unavailable
        } else {
            Self::BadRequest(err.to_string())
        }
    }
}

impl From<RpcError> for String {
    fn from(err: RpcError) -> Self {
        err.message().into_owned()
    }
}

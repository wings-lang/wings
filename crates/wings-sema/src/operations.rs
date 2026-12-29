use crate::Type;

pub struct Operation {
    pub receiver: &'static str,
    pub name: &'static str,
    arguments: &'static str,
    result: Type,
    fallible: bool,
}

impl Operation {
    pub fn result(&self) -> Type {
        if self.fallible {
            Type::Submit(Box::new(self.result.clone()))
        } else {
            self.result.clone()
        }
    }
}

impl std::fmt::Display for Operation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}.{}({}) -> {}",
            self.receiver,
            self.name,
            self.arguments,
            self.result()
        )
    }
}

pub const TELL: Operation = Operation {
    receiver: "pid",
    name: "tell",
    arguments: "msg",
    result: Type::Unit,
    fallible: false,
};
pub const TRY_TELL: Operation = Operation {
    name: "try_tell",
    fallible: true,
    ..TELL
};
pub const ASK: Operation = Operation {
    receiver: "pid",
    name: "ask",
    arguments: "msg, timeout: duration, then: handler",
    result: Type::RequestId,
    fallible: false,
};
pub const TRY_ASK: Operation = Operation {
    name: "try_ask",
    fallible: true,
    ..ASK
};
pub const SEND_AFTER: Operation = Operation {
    receiver: "pid",
    name: "send_after",
    arguments: "duration, msg",
    result: Type::Timer,
    fallible: false,
};
pub const TRY_SEND_AFTER: Operation = Operation {
    name: "try_send_after",
    fallible: true,
    ..SEND_AFTER
};
pub const MONITOR: Operation = Operation {
    receiver: "pid",
    name: "monitor",
    arguments: "handler",
    result: Type::Monitor,
    fallible: false,
};
pub const STOP: Operation = Operation {
    receiver: "self",
    name: "stop",
    arguments: "",
    result: Type::Unit,
    fallible: false,
};
pub const CANCEL_REQUEST: Operation = Operation {
    receiver: "req",
    name: "cancel",
    arguments: "",
    result: Type::Unit,
    fallible: false,
};
pub const CANCEL_TIMER: Operation = Operation {
    receiver: "timer",
    name: "cancel",
    arguments: "",
    result: Type::Bool,
    fallible: false,
};
pub const CANCEL_MONITOR: Operation = Operation {
    receiver: "mon",
    name: "cancel",
    arguments: "",
    result: Type::Bool,
    fallible: false,
};
pub const DEMONITOR: Operation = Operation {
    receiver: "mon",
    name: "demonitor",
    arguments: "",
    result: Type::Bool,
    fallible: false,
};
pub const REPLY: Operation = Operation {
    receiver: "ReplyTo<T>",
    name: "reply",
    arguments: "value: T",
    result: Type::Bool,
    fallible: false,
};

pub const OPERATIONS: &[Operation] = &[
    TELL,
    TRY_TELL,
    ASK,
    TRY_ASK,
    SEND_AFTER,
    TRY_SEND_AFTER,
    MONITOR,
    STOP,
    CANCEL_REQUEST,
    CANCEL_TIMER,
    CANCEL_MONITOR,
    DEMONITOR,
    REPLY,
];

pub const DEFER_REPLY: &str = "defer_reply() -> ReplyTo<T>";

/// Built-in non-method effect/control function signatures shared with `wings-lsp`.
pub const BUILTIN_FUNCTION_SIGNATURES: &[(&str, &str)] = &[
    ("gc", "() -> ()"),
    ("fail", "([str]) -> !"),
    ("spawn", "Actor() -> pid<Actor>"),
    ("hostcall", "(str, bytes, duration) -> bytes"),
    (
        "hostcall_async",
        "(str, bytes, duration, then: handler(ctx...)) -> req",
    ),
];

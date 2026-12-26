pub const CODES: &str = "W001, W002, W003, W004, W005";

pub fn rule(code: &str) -> Option<&'static str> {
    match code {
        "W001" => Some(
            "W001: explicit fail() after a side effect on the same path\n\
             \n\
             Trigger: fail() runs after spawn, .tell, .ask, .send_after, .monitor,\n\
             hostcall, hostcall_async, cancel or stop on the same execution path.\n\
             Mutually exclusive branches do not warn. Candidate state rolls back,\n\
             but effects already dispatched are not undone.\n\
             \n\
             Example:\n\
               actor Peer {\n\
                 pub on ping {}\n\
               }\n\
               actor Caller {\n\
                 pub on bad(p: pid<Peer>) {\n\
                   p.tell(ping)\n\
                   fail(\"boom\")\n\
                 }\n\
               }\n\
             \n\
             Fix: Validate inputs before dispatching side effects, or return an\n\
             error/Result instead of calling fail(). The side-effect location is\n\
             reported as a note next to the fail() location.\n",
        ),
        "W002" => Some(
            "W002: unused Result value\n\
             \n\
             Trigger: a Result<T, E> expression is used as a statement and its\n\
             value is silently discarded.\n\
             \n\
             Example:\n\
               fn fallible(x: int) -> Result<int, str> {\n\
                 if x < 0 { Result::Err(\"neg\") } else { Result::Ok(x) }\n\
               }\n\
               fn caller(x: int) -> int {\n\
                 fallible(x)\n\
                 0\n\
               }\n\
             \n\
             Fix: Handle the Result with match, propagate it with ?, or ignore\n\
             it explicitly with `let _ = ...` (wings-lsp offers this quick fix).\n",
        ),
        "W003" => Some(
            "W003: invalid local ReplyTo<T> handle lifecycle\n\
             \n\
             Trigger: a defer_reply() handle is immediately discarded, overwritten,\n\
             left unused on a normal path, or replied to twice on the same path.\n\
             \n\
             Fix: Return the handle from the handler, store it in actor state, and\n\
             reply at most once per path (check the bool result of .reply()).\n",
        ),
        "W004" => Some(
            "W004: local req handle overwritten without cancelling or storing\n\
             \n\
             Trigger: a mutable local variable holding a req handle from .ask() or\n\
             hostcall_async() is reassigned before cancelling or transferring it.\n\
             \n\
             Fix: Cancel the previous handle, store it in state/map/list, or use\n\
             `let _ = ...` when tracking is intentionally omitted.\n",
        ),
        "W005" => Some(
            "W005: local timer/monitor handle overwritten or reused after cancel\n\
             \n\
             Trigger: a local timer or monitor handle is overwritten before cancel/handoff,\n\
             or cancelled a second time on the same provable path.\n\
             \n\
             Fix: Cancel before overwriting, store the handle in state/collections,\n\
             or branch cleanly so handles are not reused after cancellation.\n",
        ),
        _ => None,
    }
}

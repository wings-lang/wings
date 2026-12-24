pub const CODES: &str = "W001, W002";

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
        _ => None,
    }
}

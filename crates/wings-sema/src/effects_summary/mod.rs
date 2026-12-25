//! Per-handler side-effect and error-path summary shared by CLI, diagnostics, and LSP.

mod walk;

use std::collections::{BTreeSet, HashMap};

use wings_source::{SourceId, Span};

use crate::Analysis;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EffectKind {
    StateRead(String),
    StateWrite(String),
    Send,
    Ask,
    Spawn,
    Timer,
    Monitor,
    Cancel,
    Reply,
    HostIo {
        capability: String,
        asynchronous: bool,
    },
    Unknown(String),
}

impl EffectKind {
    pub fn label(&self) -> String {
        match self {
            Self::StateRead(name) => format!("state.read({name})"),
            Self::StateWrite(name) => format!("state.write({name})"),
            Self::Send => "send".to_owned(),
            Self::Ask => "ask".to_owned(),
            Self::Spawn => "spawn".to_owned(),
            Self::Timer => "timer".to_owned(),
            Self::Monitor => "monitor".to_owned(),
            Self::Cancel => "cancel".to_owned(),
            Self::Reply => "reply".to_owned(),
            Self::HostIo {
                capability,
                asynchronous,
            } => {
                let mode = if *asynchronous { "async" } else { "sync" };
                format!("host_io({mode} {capability})")
            }
            Self::Unknown(reason) => format!("unknown({reason})"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorPathKind {
    /// Business `Result::Err` or `?` early normal return (commits candidate state; dispatched effects remain).
    ResultErr,
    /// Fallible pre-admission rejection (`try_tell`, `try_ask`, `try_send_after`).
    PreAdmissionReject,
    /// Post-admission `Reply<T>` handling (`on reply` or `Reply::*`).
    PostAdmissionReply,
    /// Managed actor fault via `fail()` (rolls back candidate state; dispatched effects remain).
    ActorFault,
}

impl ErrorPathKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ResultErr => "result_err(normal-return,commits-state)",
            Self::PreAdmissionReject => "pre_admission_reject",
            Self::PostAdmissionReply => "post_admission_reply",
            Self::ActorFault => "fail(fault,rolls-back-state)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectSite {
    pub kind: EffectKind,
    pub source: SourceId,
    pub span: Span,
    pub chain: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorPathSite {
    pub kind: ErrorPathKind,
    pub source: SourceId,
    pub span: Span,
    pub chain: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandlerEffectSummary {
    pub actor: String,
    pub handler: String,
    pub source: SourceId,
    pub span: Span,
    pub effects: Vec<EffectSite>,
    pub error_paths: Vec<ErrorPathSite>,
    pub unknown_dependencies: bool,
}

impl HandlerEffectSummary {
    /// Returns `true` only when the handler is provably free of state writes,
    /// actor/host side effects, unknown calls, and unresolved dependencies.
    pub fn is_read_only(&self) -> bool {
        if self.unknown_dependencies {
            return false;
        }
        self.effects
            .iter()
            .all(|site| matches!(site.kind, EffectKind::StateRead(_)))
    }

    pub fn has_unknown(&self) -> bool {
        self.unknown_dependencies
            || self
                .effects
                .iter()
                .any(|site| matches!(site.kind, EffectKind::Unknown(_)))
    }

    pub fn format_hover(&self) -> String {
        let mut eff_labels: BTreeSet<String> =
            self.effects.iter().map(|site| site.kind.label()).collect();
        if self.unknown_dependencies {
            eff_labels.insert("unknown(missing-dependencies)".to_owned());
        }
        let eff_str = if eff_labels.is_empty() {
            "none".to_owned()
        } else {
            eff_labels.into_iter().collect::<Vec<_>>().join(", ")
        };
        let err_labels: BTreeSet<&'static str> = self
            .error_paths
            .iter()
            .map(|site| site.kind.label())
            .collect();
        let err_str = if err_labels.is_empty() {
            "none".to_owned()
        } else {
            err_labels.into_iter().collect::<Vec<_>>().join(", ")
        };
        let mode = if self.has_unknown() {
            "unknown"
        } else if self.is_read_only() {
            "read-only"
        } else {
            "effectful"
        };
        format!("mode: {mode}\neffects: {eff_str}\nerror paths: {err_str}")
    }
}

pub fn summarize_analysis(
    analysis: &Analysis,
    unknown_dependencies: bool,
) -> Vec<HandlerEffectSummary> {
    let top_fns: HashMap<&str, walk::FnEntry<'_>> = analysis
        .parsed
        .program
        .functions
        .iter()
        .enumerate()
        .map(|(index, func)| {
            let source = analysis
                .sources
                .functions
                .get(index)
                .copied()
                .unwrap_or_default();
            (func.name.text.as_str(), walk::FnEntry { func, source })
        })
        .collect();
    let mut summaries = Vec::new();
    for (index, actor) in analysis.parsed.program.actors.iter().enumerate() {
        let actor_source = analysis
            .sources
            .actors
            .get(index)
            .copied()
            .unwrap_or_default();
        for handler in &actor.handlers {
            summaries.push(walk::summarize_handler(
                actor,
                actor_source,
                handler,
                &top_fns,
                unknown_dependencies,
            ));
        }
    }
    summaries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_read_only_query_from_mutating_and_effectful_handlers() {
        let src = r#"
actor Peer {
  pub on ping {}
}
actor Counter {
  state count = 0
  fn log_io() -> bytes {
    hostcall("clock.now_ms", b"", 1s)
  }
  pub on get -> int { count }
  pub on inc -> int {
    count += 1
    count
  }
  pub on notify(p: pid<Peer>) -> bool {
    p.try_tell(ping)
  }
  pub on audited -> bytes {
    log_io()
  }
  pub on guarded(ok: bool) -> Result<int, str> {
    if ok { Result::Ok(count) } else { Result::Err("bad") }
  }
  pub on crash {
    fail("boom")
  }
}
"#;
        let analysis = crate::analyze(src);
        let summaries = summarize_analysis(&analysis, false);
        let find = |actor: &str, handler: &str| {
            summaries
                .iter()
                .find(|s| s.actor == actor && s.handler == handler)
                .unwrap()
        };
        let get = find("Counter", "get");
        assert!(get.is_read_only());
        assert!(
            get.effects
                .iter()
                .any(|e| e.kind == EffectKind::StateRead("count".into()))
        );

        let inc = find("Counter", "inc");
        assert!(!inc.is_read_only());
        assert!(
            inc.effects
                .iter()
                .any(|e| e.kind == EffectKind::StateWrite("count".into()))
        );

        let notify = find("Counter", "notify");
        assert!(!notify.is_read_only());
        assert!(notify.effects.iter().any(|e| e.kind == EffectKind::Send));
        assert!(
            notify
                .error_paths
                .iter()
                .any(|e| e.kind == ErrorPathKind::PreAdmissionReject)
        );

        let audited = find("Counter", "audited");
        let io = audited
            .effects
            .iter()
            .find(|e| matches!(e.kind, EffectKind::HostIo { .. }))
            .unwrap();
        assert_eq!(io.chain, vec!["log_io".to_owned()]);

        let guarded = find("Counter", "guarded");
        assert!(
            guarded
                .error_paths
                .iter()
                .any(|e| e.kind == ErrorPathKind::ResultErr)
        );

        let crash = find("Counter", "crash");
        assert!(
            crash
                .error_paths
                .iter()
                .any(|e| e.kind == ErrorPathKind::ActorFault)
        );
    }

    #[test]
    fn missing_dependencies_never_report_read_only_or_no_effects() {
        let src = r#"
actor Service {
  pub on ping -> int { 1 }
}
"#;
        let analysis = crate::analyze(src);
        let summaries = summarize_analysis(&analysis, true);
        let ping = &summaries[0];
        assert!(!ping.is_read_only());
        assert!(ping.has_unknown());
        let hover = ping.format_hover();
        assert!(hover.contains("unknown"), "{hover}");
        assert!(!hover.contains("effects: none"), "{hover}");
    }
}

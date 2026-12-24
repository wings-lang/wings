use serde::{Deserialize, Serialize};

use super::Manifest;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionInfo {
    pub name: String,
    /// 1-based source line of the function declaration, when compiled from source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

impl Manifest {
    /// Resolves a generated fault-stack frame id to its function name and
    /// 1-based declaration line. Frame ids 0..handlers map to handlers, the
    /// next id is the initializer, and the rest map to `functions`.
    pub fn frame(&self, id: u32) -> Option<(&str, Option<u32>)> {
        let index = usize::try_from(id).ok()?;
        if let Some(handler) = self.handlers.get(index) {
            return Some((handler.name.as_str(), handler.source_line));
        }
        if index == self.handlers.len() {
            return Some(("$init", None));
        }
        let procedure = index.checked_sub(self.handlers.len() + 1)?;
        self.functions
            .get(procedure)
            .map(|function| (function.name.as_str(), function.source_line))
    }
}

use serde::{Deserialize, Serialize};

use crate::valid_name;

pub const MAX_SUPERVISOR_CHILDREN: usize = 8;
pub const MAX_SUPERVISOR_RESTARTS: u32 = 64;
pub const MAX_SUPERVISOR_WITHIN_MS: u64 = 86_400_000;
pub const MAX_SUPERVISOR_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SupervisorStrategy {
    OneForOne,
    OneForAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildRestart {
    Permanent,
    Transient,
    Temporary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisorChildSpec {
    pub name: String,
    pub actor: String,
    pub restart: ChildRestart,
    pub start_handler: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisorSpec {
    pub strategy: SupervisorStrategy,
    pub max_restarts: u32,
    pub within_ms: u64,
    pub children: Vec<SupervisorChildSpec>,
}

pub fn validate_supervisor_spec(spec: &SupervisorSpec) -> Result<(), String> {
    if spec.max_restarts > MAX_SUPERVISOR_RESTARTS {
        return Err(format!(
            "supervisor max_restarts exceeds {MAX_SUPERVISOR_RESTARTS}"
        ));
    }
    if !(1..=MAX_SUPERVISOR_WITHIN_MS).contains(&spec.within_ms) {
        return Err(format!(
            "supervisor within_ms must be within 1..={MAX_SUPERVISOR_WITHIN_MS}"
        ));
    }
    if spec.children.is_empty() || spec.children.len() > MAX_SUPERVISOR_CHILDREN {
        return Err(format!(
            "supervisor requires 1..={MAX_SUPERVISOR_CHILDREN} children"
        ));
    }
    let mut names = std::collections::HashSet::new();
    for child in &spec.children {
        if !valid_name(&child.name) || !names.insert(child.name.as_str()) {
            return Err("invalid or duplicate supervisor child name".into());
        }
        if !valid_name(&child.actor) {
            return Err("invalid supervisor child actor name".into());
        }
    }
    Ok(())
}

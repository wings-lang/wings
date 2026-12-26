//! JSON application contract derivation for `wings api <input> --format json` (P1.7).
//!
//! Derives parameters, replies, nullability, and error representations directly
//! from the analyzed public handlers, RPC allowlist, and HTTP route configuration.
//! Private handlers, unallowlisted entrypoints, and internal handles are never exported.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};
use wings_sema::{ActorTables, Analysis, HandlerKind, Type};

fn encode_type(ty: &Type, tables: &ActorTables, context: &str) -> Result<Value, String> {
    match ty {
        Type::Int => Ok(json!({"kind": "int", "nullable": false})),
        Type::Float => Ok(json!({"kind": "float", "nullable": false})),
        Type::Bool => Ok(json!({"kind": "bool", "nullable": false})),
        Type::String => Ok(json!({"kind": "str", "nullable": false})),
        Type::Bytes => Ok(json!({"kind": "bytes", "nullable": false})),
        Type::Json => Ok(json!({"kind": "json", "nullable": false})),
        Type::Unit => Ok(json!({"kind": "unit", "nullable": false})),
        Type::Duration => Ok(json!({"kind": "duration", "nullable": false})),
        Type::Size => Ok(json!({"kind": "size", "nullable": false})),
        Type::Optional(inner) => {
            let mut encoded = encode_type(inner, tables, context)?;
            if let Some(obj) = encoded.as_object_mut() {
                obj.insert("nullable".into(), Value::Bool(true));
            }
            Ok(encoded)
        }
        Type::List(inner) => Ok(json!({
            "kind": "list",
            "nullable": false,
            "element": encode_type(inner, tables, context)?,
        })),
        Type::Struct(name) => {
            if let Some(schema) = tables.structs.iter().find(|s| s.name == *name) {
                let mut fields = Vec::with_capacity(schema.fields.len());
                for (field_name, field_ty) in &schema.fields {
                    fields.push(json!({
                        "name": field_name,
                        "type": encode_type(field_ty, tables, context)?,
                    }));
                }
                Ok(json!({
                    "kind": "struct",
                    "name": name,
                    "nullable": false,
                    "fields": fields,
                }))
            } else {
                Ok(json!({"kind": "struct", "name": name, "nullable": false}))
            }
        }
        Type::Enum(name) => Ok(json!({"kind": "enum", "name": name, "nullable": false})),
        Type::Pid
        | Type::ActorPid(_)
        | Type::ServicePid(_)
        | Type::RequestId
        | Type::Timer
        | Type::Monitor
        | Type::ReplyTo(_)
        | Type::Function { .. }
        | Type::Map(_, _)
        | Type::EmptyList
        | Type::EmptyMap
        | Type::Opaque(_, _)
        | Type::ExitReason
        | Type::Never
        | Type::Reply(_)
        | Type::Submit(_)
        | Type::Tuple(_)
        | Type::Null
        | Type::Message { .. }
        | Type::Unknown => Err(format!(
            "contract cannot express type '{ty}' in {context}; internal handles and non-JSON types are not exportable"
        )),
    }
}

fn find_actor<'a>(
    analysis: &'a Analysis,
    name: &str,
) -> Option<(&'a wings_syntax::ast::Actor, &'a ActorTables)> {
    analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
        .find(|(actor, _)| actor.name.text == name)
}

fn export_handler(
    actor_name: &str,
    handler_name: &str,
    sig: &wings_sema::HandlerSignature,
    tables: &ActorTables,
    http_path: Option<String>,
) -> Result<Value, String> {
    let mut params = Vec::with_capacity(sig.parameters.len());
    for (idx, (param_name, param_ty)) in sig.parameters.iter().enumerate() {
        let ctx = format!("{actor_name}.{handler_name} parameter '{param_name}'");
        params.push(json!({
            "position": idx,
            "name": param_name,
            "type": encode_type(param_ty, tables, &ctx)?,
        }));
    }
    let reply = match &sig.reply {
        Some(ty) => encode_type(ty, tables, &format!("{actor_name}.{handler_name} reply"))?,
        None => json!({"kind": "unit", "nullable": false}),
    };
    let mode = match sig.kind {
        HandlerKind::Request => "request",
        HandlerKind::Message => "one_way",
        HandlerKind::Reply => "reply",
        HandlerKind::Down => "down",
    };
    let mut entry = json!({
        "actor": actor_name,
        "handler": handler_name,
        "mode": mode,
        "parameters": params,
        "reply": reply,
        "errors": {
            "transport": ["400 Bad Request", "404 Not Found", "500 Internal Server Error", "503 Service Unavailable", "504 Gateway Timeout"]
        }
    });
    if let Some(path) = http_path
        && let Some(obj) = entry.as_object_mut()
    {
        obj.insert("http_path".into(), Value::String(path));
    }
    Ok(entry)
}

pub(crate) fn derive_contract(analysis: &Analysis, entry_path: &Path) -> Result<Value, String> {
    let entry_actor_name = match &analysis.target {
        Some(wings_sema::project::Target::App(start)) => Some(start.as_str()),
        _ => analysis
            .parsed
            .program
            .actors
            .first()
            .map(|a| a.name.text.as_str()),
    };

    let rpc_allowlist: HashSet<&str> = analysis
        .rpc
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();

    let mut source_public = Vec::new();
    let mut rpc_endpoints = Vec::new();
    let mut unexposed_public = Vec::new();

    if let Some(actor_name) = entry_actor_name
        && let Some((actor, tables)) = find_actor(analysis, actor_name)
    {
        for (handler, sig) in actor.handlers.iter().zip(&tables.handlers) {
            if !sig.is_pub || matches!(sig.kind, HandlerKind::Reply | HandlerKind::Down) {
                continue;
            }
            source_public.push(handler.name.text.clone());
            if rpc_allowlist.contains(handler.name.text.as_str()) {
                rpc_endpoints.push(export_handler(
                    actor_name,
                    &handler.name.text,
                    sig,
                    tables,
                    Some(format!("/{}", handler.name.text)),
                )?);
            } else {
                unexposed_public.push(handler.name.text.clone());
            }
        }
    }

    let mut http_routes = Vec::new();
    if let Some(spec) = &analysis.http_route {
        for segment in spec.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let parts: Vec<&str> = segment.split(':').collect();
            if parts.len() != 3 {
                return Err(format!("invalid http_route specification '{segment}'"));
            }
            let (prefix, target_actor, handlers_csv) = (parts[0], parts[1], parts[2]);
            let Some((actor, tables)) = find_actor(analysis, target_actor) else {
                return Err(format!(
                    "http_route target actor '{target_actor}' not found"
                ));
            };
            for hname in handlers_csv
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Some((_, sig)) = actor
                    .handlers
                    .iter()
                    .zip(&tables.handlers)
                    .find(|(h, _)| h.name.text == hname)
                else {
                    return Err(format!(
                        "http_route handler '{target_actor}.{hname}' not found"
                    ));
                };
                if !sig.is_pub {
                    return Err(format!(
                        "http_route handler '{target_actor}.{hname}' must be pub on"
                    ));
                }
                http_routes.push(export_handler(
                    target_actor,
                    hname,
                    sig,
                    tables,
                    Some(format!("/{prefix}/{{id}}/{hname}")),
                )?);
            }
        }
    }

    Ok(json!({
        "version": 1,
        "entry": entry_path.display().to_string(),
        "start_actor": entry_actor_name,
        "exposure": {
            "source_public": source_public,
            "rpc_allowlisted": analysis.rpc.clone().unwrap_or_default(),
            "unexposed_public": unexposed_public,
            "http_route": analysis.http_route,
        },
        "rpc": rpc_endpoints,
        "http_routes": http_routes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omits_private_and_unallowlisted_handlers_and_exports_allowlisted_ones() {
        let src = r#"
actor Main {
  on secret -> bool => true
  pub on check -> bool => true
  pub on add(left: int, right: int) -> int => left + right
}
"#;
        let mut analysis = wings_sema::analyze(src);
        analysis.target = Some(wings_sema::project::Target::App("Main".into()));
        // Negative: no RPC allowlist exports nothing.
        let denied = derive_contract(&analysis, Path::new("main.wings")).unwrap();
        assert!(denied["rpc"].as_array().unwrap().is_empty());
        assert_eq!(
            denied["exposure"]["unexposed_public"],
            json!(["check", "add"])
        );

        // Positive: allowlist check and add; private `secret` is never exported.
        analysis.rpc = Some(vec!["check".into(), "add".into()]);
        let allowed = derive_contract(&analysis, Path::new("main.wings")).unwrap();
        let rpc = allowed["rpc"].as_array().unwrap();
        assert_eq!(rpc.len(), 2);
        assert_eq!(rpc[0]["handler"], "check");
        assert_eq!(rpc[1]["handler"], "add");
        assert_eq!(rpc[1]["parameters"][0]["name"], "left");
        assert_eq!(rpc[1]["parameters"][1]["name"], "right");
    }

    #[test]
    fn rejects_non_expressible_internal_handle_types() {
        let src = r#"
actor Peer {
  pub on ping {}
}
actor Main {
  pub on bad(target: pid<Peer>) -> bool => true
}
"#;
        let mut analysis = wings_sema::analyze(src);
        analysis.target = Some(wings_sema::project::Target::App("Main".into()));
        analysis.rpc = Some(vec!["bad".into()]);
        let err = derive_contract(&analysis, Path::new("main.wings")).unwrap_err();
        assert!(err.contains("cannot express type"), "{err}");
    }
}

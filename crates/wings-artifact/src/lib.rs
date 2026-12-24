use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use wings_abi::{HandlerKind, SCALAR_ABI_VERSION, ValueType, host_target};
pub use wings_abi::{MAX_NAME_BYTES, valid_name};

mod frame;
mod preflight;
mod route;
mod supervisor;
mod symbols;
pub use frame::FunctionInfo;
pub use route::HttpTable;
pub use symbols::{
    bundle_direct_handler_symbol, bundle_direct_meta_symbol, bundle_handler_symbol,
    bundle_initializer_symbol, direct_handler_symbol, handler_symbol, library_name,
};

pub const FORMAT_VERSION: u32 = 9;
pub const BUNDLE_FORMAT_VERSION: u32 = 10;
pub const MAX_BUNDLE_ACTORS: usize = 32;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_BUNDLE_MANIFEST_BYTES: u64 = 512 * 1024;
pub const MAX_LIBRARY_BYTES: u64 = 64 * 1024 * 1024;
pub const INITIALIZER_SYMBOL: &str = "wings_scalar_init";
pub const DIRECT_META_SYMBOL: &str = "wings_scalar_direct_meta";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_route: Option<HttpTable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc: Option<Vec<usize>>,
    pub format: u32,
    pub abi: u32,
    pub target: String,
    pub entry: String,
    pub exports: Vec<(String, String)>,
    pub pid_targets: Vec<(String, String)>,
    pub actors: Vec<Manifest>,
}

impl BundleManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.format != BUNDLE_FORMAT_VERSION || self.abi != SCALAR_ABI_VERSION {
            return Err("unsupported bundle format or scalar ABI version".into());
        }
        if self.target != host_target()? {
            return Err("bundle target does not match this runtime host".into());
        }
        if self.actors.is_empty() || self.actors.len() > MAX_BUNDLE_ACTORS {
            return Err("bundle requires 1..=32 actors".into());
        }
        let mut seen = HashSet::new();
        for actor in &self.actors {
            actor.validate()?;
            if actor.target != self.target || actor.abi != self.abi {
                return Err("bundle actor target or ABI does not match bundle".into());
            }
            if actor.process.contains(['/', '\\', '.']) || !seen.insert(actor.process.as_str()) {
                return Err("invalid or duplicate actor name in bundle".into());
            }
        }
        let entry = self
            .actors
            .iter()
            .find(|actor| actor.process == self.entry)
            .ok_or("bundle entry actor is not listed in bundle actors")?;
        let mut methods = HashSet::new();
        for (method, actor) in &self.pid_targets {
            if !seen.contains(actor.as_str())
                || !methods.insert(method)
                || !entry
                    .handlers
                    .iter()
                    .any(|handler| handler.name == *method && handler.reply == Some(ValueType::Pid))
            {
                return Err("invalid or duplicate bundle PID target".into());
            }
        }
        let mut names = HashSet::new();
        for (name, actor) in &self.exports {
            if !valid_name(name) || name.contains(['/', '\\', '.', ':']) || !names.insert(name) {
                return Err("invalid or duplicate bundle export name".into());
            }
            if !seen.contains(actor.as_str()) {
                return Err("bundle export refers to an unknown actor".into());
            }
        }
        if !self
            .exports
            .iter()
            .any(|(name, actor)| name == &self.entry && actor == &self.entry)
        {
            return Err("bundle entry must be exported under its own name".into());
        }
        if let Some(rpc) = &self.rpc {
            let mut seen_rpc = HashSet::new();
            for &index in rpc {
                let handler = entry
                    .handlers
                    .get(index)
                    .ok_or("invalid bundle rpc handler index")?;
                if !seen_rpc.insert(index) || handler.is_system() || !handler.public {
                    return Err(
                        "bundle rpc list requires distinct public non-system entry handlers".into(),
                    );
                }
            }
        }
        if let Some(route) = &self.http_route {
            route.validate(self, entry)?;
        }
        supervisor::validate_bundle_supervisors(&self.actors)?;
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_BUNDLE_MANIFEST_BYTES {
            return Err("bundle manifest exceeds 512 KiB".into());
        }
        Ok(bytes)
    }

    pub fn read(directory: &Path) -> Result<Self, String> {
        let path = directory.join("bundle.json");
        manifest_file_size_with_limit(
            &std::fs::metadata(&path).map_err(|error| error.to_string())?,
            MAX_BUNDLE_MANIFEST_BYTES,
        )?;
        let mut file = File::open(path).map_err(|error| error.to_string())?;
        let length = manifest_file_size_with_limit(
            &file.metadata().map_err(|error| error.to_string())?,
            MAX_BUNDLE_MANIFEST_BYTES,
        )?;
        Self::decode(&read_manifest_bytes(&mut file, length)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() as u64 > MAX_BUNDLE_MANIFEST_BYTES {
            return Err("bundle manifest exceeds 512 KiB".into());
        }
        preflight::check(bytes)?;
        let manifest: Self = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        manifest.validate()?;
        Ok(manifest)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handler {
    pub name: String,
    #[serde(default)]
    pub public: bool,
    #[serde(default = "default_handler_kind")]
    pub kind: HandlerKind,
    pub parameters: Vec<(String, ValueType)>,
    pub reply: Option<ValueType>,
    #[serde(default)]
    pub completion: Option<ValueType>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<ValueType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_parameters: Option<Vec<ValueType>>,
    /// 1-based source line of the handler declaration, when compiled from source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

fn default_handler_kind() -> HandlerKind {
    HandlerKind::Message
}

impl Handler {
    pub fn resolved_kind(&self) -> HandlerKind {
        self.kind
    }

    pub fn is_completion(&self) -> bool {
        self.kind == HandlerKind::Reply
    }

    pub fn is_down(&self) -> bool {
        self.kind == HandlerKind::Down
    }

    pub fn is_system(&self) -> bool {
        self.kind.is_system()
    }

    pub fn completion_reply(&self) -> Option<ValueType> {
        if self.kind != HandlerKind::Reply {
            return None;
        }
        wings_abi::completion_reply_with_context(
            self.completion,
            self.reply,
            &self.parameters,
            self.context.len(),
        )
    }

    fn validate_source_parameters(
        &self,
        records: &[wings_abi::RecordSchema],
    ) -> Result<(), String> {
        let Some(source) = &self.source_parameters else {
            return Ok(());
        };
        let max_nodes = wings_abi::MAX_RECORD_REPLY_NODES;
        if self.is_completion()
            || source.len() > max_nodes
            || !source
                .iter()
                .any(|ty| matches!(ty, ValueType::RecordRef(_)))
        {
            return Err("invalid source parameter schema".into());
        }
        let mut leaves = self.parameters.iter().map(|(_, ty)| *ty);
        let mut nodes = 0;
        for &ty in source {
            if let ValueType::RecordRef(schema) = ty {
                let expansion = wings_abi::expand_record_schema(records, schema)?;
                nodes += expansion.nodes;
                if !expansion.fields[..expansion.count]
                    .iter()
                    .all(|ty| leaves.next() == Some(*ty))
                {
                    return Err("source parameters do not match their flattened ABI types".into());
                }
            } else {
                nodes += 1;
                if leaves.next() != Some(ty) {
                    return Err("source parameters do not match their flattened ABI types".into());
                }
            }
            if nodes > max_nodes {
                return Err("source parameter expansion exceeds 64 total nodes".into());
            }
        }
        if leaves.next().is_some() {
            return Err("source parameters do not match their flattened ABI types".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub capabilities: Vec<(String, bool)>,
    pub format: u32,
    pub abi: u32,
    pub target: String,
    pub process: String,
    pub state: ValueType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub init_parameters: Vec<(String, ValueType)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_source_parameters: Option<Vec<ValueType>>,
    pub handlers: Vec<Handler>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<FunctionInfo>,
    #[serde(default)]
    pub records: Vec<wings_abi::RecordSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub list_schemas: Vec<ValueType>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub map_schemas: Vec<wings_abi::MapSchema>,
    /// Whether any state, handler signature or instruction of this actor
    /// touches the managed heap. Language `spawn` gives a child a heap only
    /// when its own actor type needs one, instead of copying the parent's.
    /// Missing in hand-written manifests means `true` (always safe).
    #[serde(default = "manifest_uses_heap_default")]
    pub uses_heap: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<wings_abi::SupervisorSpec>,
}

fn manifest_uses_heap_default() -> bool {
    true
}

impl Manifest {
    pub fn validate(&self) -> Result<(), String> {
        let mut capabilities = HashSet::new();
        for requirement in &self.capabilities {
            let name = &requirement.0;
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
                || !capabilities.insert(requirement)
            {
                return Err("invalid or duplicate actor capability".into());
            }
        }
        wings_abi::validate_schemas(&self.records, &self.list_schemas, &self.map_schemas)?;
        let bad_type = |ty: ValueType| {
            matches!(ty, ValueType::TypedListRef(idx) if usize::from(idx) >= self.list_schemas.len())
                || matches!(ty, ValueType::MapRef(idx) if usize::from(idx) >= self.map_schemas.len())
        };
        if matches!(self.state, ValueType::RecordRef(index) if usize::from(index) >= self.records.len())
            || bad_type(self.state)
            || self.init_parameters.iter().any(|(_, ty)| {
                matches!(ty, ValueType::RecordRef(_))
                    || wings_abi::contains_request_id(
                        *ty,
                        &self.records,
                        &self.list_schemas,
                        &self.map_schemas,
                    )
                    || bad_type(*ty)
            })
            || self.handlers.iter().any(|handler| {
                handler
                    .parameters
                    .iter()
                    .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)) || bad_type(*ty))
                    || matches!(handler.reply, Some(ValueType::RecordRef(index)) if usize::from(index) >= self.records.len())
                    || handler.reply.is_some_and(bad_type)
                    || matches!(handler.completion, Some(ValueType::RecordRef(index)) if usize::from(index) >= self.records.len())
                    || handler.completion.is_some_and(bad_type)
            })
        {
            return Err(
                "invalid named record state or external record signature".into(),
            );
        }
        if self.init_parameters.len() > 64 {
            return Err("invalid initializer parameter count".into());
        }
        {
            let mut init_names = HashSet::new();
            for (name, _) in &self.init_parameters {
                if !valid_name(name) || !init_names.insert(name) {
                    return Err("invalid or duplicate initializer parameter name".into());
                }
            }
        }
        if let Some(source) = &self.init_source_parameters {
            let max_nodes = wings_abi::MAX_RECORD_REPLY_NODES;
            if source.len() > max_nodes
                || !source
                    .iter()
                    .any(|ty| matches!(ty, ValueType::RecordRef(_)))
            {
                return Err("invalid initializer source parameter schema".into());
            }
            let mut leaves = self.init_parameters.iter().map(|(_, ty)| *ty);
            let mut nodes = 0;
            for &ty in source {
                if let ValueType::RecordRef(schema) = ty {
                    let expansion = wings_abi::expand_record_schema(&self.records, schema)?;
                    nodes += expansion.nodes;
                    if !expansion.fields[..expansion.count]
                        .iter()
                        .all(|ty| leaves.next() == Some(*ty))
                    {
                        return Err(
                            "initializer source parameters do not match flattened ABI types".into(),
                        );
                    }
                } else {
                    nodes += 1;
                    if leaves.next() != Some(ty) {
                        return Err(
                            "initializer source parameters do not match flattened ABI types".into(),
                        );
                    }
                }
                if nodes > max_nodes {
                    return Err(
                        "initializer source parameter expansion exceeds 64 total nodes".into(),
                    );
                }
            }
            if leaves.next().is_some() {
                return Err(
                    "initializer source parameters do not match flattened ABI types".into(),
                );
            }
        }
        if self.format != FORMAT_VERSION || self.abi != SCALAR_ABI_VERSION {
            return Err("unsupported artifact format or scalar ABI version".into());
        }
        if self.target != host_target()? {
            return Err("artifact target does not match this runtime host".into());
        }
        if !valid_name(&self.process) || self.handlers.len() > 128 {
            return Err("invalid process name or handler count".into());
        }
        if self.handlers.iter().any(|handler| {
            handler.reply.is_some_and(|ty| {
                wings_abi::contains_request_id(
                    ty,
                    &self.records,
                    &self.list_schemas,
                    &self.map_schemas,
                )
            }) || handler.parameters.iter().enumerate().any(|(idx, (_, ty))| {
                wings_abi::contains_request_id(
                    *ty,
                    &self.records,
                    &self.list_schemas,
                    &self.map_schemas,
                ) && !(handler.kind == HandlerKind::Reply && idx == 0)
            })
        }) {
            return Err(
                "RequestId is only allowed as the first parameter of Reply handlers".into(),
            );
        }
        let mut names = HashSet::new();
        for handler in &self.handlers {
            if !valid_name(&handler.name)
                || !names.insert(&handler.name)
                || handler.parameters.len() > 64
            {
                return Err("invalid or duplicate handler name, or too many parameters".into());
            }
            let mut parameters = HashSet::new();
            for (name, _) in &handler.parameters {
                if !valid_name(name) || !parameters.insert(name) {
                    return Err("invalid or duplicate parameter name".into());
                }
            }
            if handler.is_system() && handler.public {
                return Err("system handlers cannot be public".into());
            }
            match handler.kind {
                HandlerKind::Message => {
                    if handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                    {
                        return Err("invalid Message handler metadata".into());
                    }
                }
                HandlerKind::Request => {
                    if handler.reply.is_none()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                    {
                        return Err("invalid Request handler metadata".into());
                    }
                }
                HandlerKind::Down => {
                    if handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                        || handler.source_parameters.is_some()
                        || handler.parameters.len() != 2
                        || handler.parameters[0].1 != ValueType::Pid
                        || handler.parameters[1].1 != ValueType::Int
                    {
                        return Err("invalid Down handler signature".into());
                    }
                }
                HandlerKind::Reply => {
                    if handler.reply.is_some() || handler.source_parameters.is_some() {
                        return Err("invalid Reply handler metadata".into());
                    }
                    if handler
                        .context
                        .iter()
                        .any(|ty| !wings_abi::is_supported_context_type(*ty))
                    {
                        return Err("unsupported Reply handler context type".into());
                    }
                    let ctx_len = handler.context.len();
                    if let Some(ValueType::RecordRef(schema)) = handler.completion {
                        if handler.parameters.len() < 2 + ctx_len
                            || handler.parameters[0].1 != ValueType::RequestId
                            || handler.parameters[1].1 != ValueType::Int
                        {
                            return Err("invalid named record completion signature".into());
                        }
                        let expansion = wings_abi::expand_record_schema(&self.records, schema)?;
                        if handler.parameters.len() != expansion.count + 2 + ctx_len
                            || handler.parameters[2..2 + expansion.count]
                                .iter()
                                .zip(&expansion.fields[..expansion.count])
                                .any(|((_, actual), expected)| actual != expected)
                            || handler.parameters[2 + expansion.count..]
                                .iter()
                                .zip(&handler.context)
                                .any(|((_, actual), expected)| actual != expected)
                        {
                            return Err(
                                "named record completion fields do not match its schema".into()
                            );
                        }
                    } else if handler.completion.is_some() {
                        return Err(
                            "explicit completion metadata is reserved for named records".into()
                        );
                    } else {
                        if handler.completion_reply().is_none()
                            || handler.parameters[3..]
                                .iter()
                                .zip(&handler.context)
                                .any(|((_, actual), expected)| actual != expected)
                        {
                            return Err("invalid Reply handler signature".into());
                        }
                    }
                }
                HandlerKind::Supervisor => {
                    if self.supervisor.is_none()
                        || handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                        || handler.source_parameters.is_some()
                    {
                        return Err("invalid Supervisor handler metadata".into());
                    }
                }
            }
            if let Some(ValueType::RecordRef(schema)) = handler.reply {
                wings_abi::expand_record_schema(&self.records, schema)?;
            }
            handler.validate_source_parameters(&self.records)?;
        }
        if let Some(spec) = &self.supervisor {
            supervisor::validate_manifest_supervisor(spec, &self.handlers)?;
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("artifact manifest exceeds 64 KiB".into());
        }
        Ok(bytes)
    }

    pub fn read(directory: &Path) -> Result<Self, String> {
        let path = directory.join("manifest.json");
        manifest_file_size(&std::fs::metadata(&path).map_err(|error| error.to_string())?)?;
        let mut file = File::open(path).map_err(|error| error.to_string())?;
        let length = manifest_file_size(&file.metadata().map_err(|error| error.to_string())?)?;
        let bytes = read_manifest_bytes(&mut file, length)?;
        preflight::check(&bytes)?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        manifest.validate()?;
        Ok(manifest)
    }
}

fn read_manifest_bytes(reader: &mut impl Read, length: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|error| error.to_string())?;
    bytes.resize(length, 0);
    reader
        .read_exact(&mut bytes)
        .map_err(|error| error.to_string())?;
    if reader.read(&mut [0]).map_err(|error| error.to_string())? != 0 {
        return Err("artifact manifest changed while reading".into());
    }
    Ok(bytes)
}

fn manifest_file_size(metadata: &std::fs::Metadata) -> Result<usize, String> {
    manifest_file_size_with_limit(metadata, MAX_MANIFEST_BYTES)
}

fn manifest_file_size_with_limit(
    metadata: &std::fs::Metadata,
    limit: u64,
) -> Result<usize, String> {
    if !metadata.is_file() {
        return Err("artifact manifest must be a regular file".into());
    }
    if metadata.len() > limit {
        return Err(if limit == MAX_MANIFEST_BYTES {
            "artifact manifest exceeds 64 KiB".into()
        } else {
            "bundle manifest exceeds 512 KiB".into()
        });
    }
    usize::try_from(metadata.len()).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[test]
    fn fixed_manifest_read_accepts_exact_lengths_and_rejects_growth() {
        for length in [0, 1, MAX_MANIFEST_BYTES as usize] {
            let bytes = vec![b' '; length];
            assert_eq!(
                read_manifest_bytes(&mut Cursor::new(&bytes), length).unwrap(),
                bytes
            );
            let longer = vec![b' '; length + 1];
            let mut reader = Cursor::new(&longer);
            assert_eq!(
                read_manifest_bytes(&mut reader, length).unwrap_err(),
                "artifact manifest changed while reading"
            );
            assert_eq!(reader.position(), length as u64 + 1);
        }
    }

    #[test]
    fn fixed_manifest_read_rejects_truncation_and_read_errors() {
        for length in [1, MAX_MANIFEST_BYTES as usize] {
            let bytes = vec![b' '; length - 1];
            assert!(read_manifest_bytes(&mut Cursor::new(&bytes), length).is_err());
        }
        struct Unavailable;
        impl Read for Unavailable {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unavailable",
                ))
            }
        }
        for length in [0, 1] {
            assert_eq!(
                read_manifest_bytes(&mut Unavailable, length).unwrap_err(),
                "unavailable"
            );
        }
    }

    #[test]
    fn decode_rejects_malformed_oversized_and_hostile_bundle_manifests() {
        for bad in [
            b"".as_slice(),
            b"{",
            b"null",
            b"[]",
            b"{\"format\":999,\"abi\":1,\"target\":\"x\",\"entry\":\"A\",\"actors\":[\"A\"]}",
            b"{\"format\":1,\"abi\":1,\"target\":\"x\",\"entry\":\"A\",\"actors\":[]}",
            b"{\"format\":1,\"abi\":1,\"target\":\"x\",\"entry\":\"../evil\",\"actors\":[\"../evil\"]}",
            b"{\"format\":1,\"abi\":1,\"target\":\"x\",\"entry\":\"A\",\"actors\":[\"A\",\"A\"]}",
        ] {
            let bundle_ok = serde_json::from_slice::<BundleManifest>(bad)
                .ok()
                .is_some_and(|m| m.validate().is_ok());
            assert!(!bundle_ok);
            let manifest_ok = serde_json::from_slice::<Manifest>(bad)
                .ok()
                .is_some_and(|m| m.validate().is_ok());
            assert!(!manifest_ok);
        }

        for invalid_name in ["", "a\0b", "a\nb", &"a".repeat(MAX_NAME_BYTES + 1)] {
            assert!(!valid_name(invalid_name));
        }

        let target = host_target().expect("supported host target").to_string();
        let make_actor = |name: &str| Manifest {
            format: FORMAT_VERSION,
            abi: wings_abi::SCALAR_ABI_VERSION,
            target: target.clone(),
            process: name.into(),
            state: ValueType::Int,
            init_parameters: vec![],
            init_source_parameters: None,
            handlers: vec![],
            records: vec![],
            list_schemas: vec![],
            map_schemas: vec![],
            uses_heap: true,
            capabilities: vec![],
            supervisor: None,
            functions: Vec::new(),
        };
        for hostile_actor in ["../evil", "a/b", "a\\b", ".hidden", "A.B"] {
            let bundle = BundleManifest {
                http_route: None,
                rpc: None,
                format: BUNDLE_FORMAT_VERSION,
                abi: wings_abi::SCALAR_ABI_VERSION,
                target: target.clone(),
                entry: hostile_actor.into(),
                exports: vec![],
                pid_targets: vec![],
                actors: vec![make_actor(hostile_actor)],
            };
            assert!(bundle.validate().is_err());
        }

        let too_many_actors: Vec<Manifest> = (0..=MAX_BUNDLE_ACTORS)
            .map(|i| make_actor(&format!("Actor{i}")))
            .collect();
        let invalid_bundle = BundleManifest {
            http_route: None,
            rpc: None,
            format: BUNDLE_FORMAT_VERSION,
            abi: wings_abi::SCALAR_ABI_VERSION,
            target: target.clone(),
            entry: "Actor0".into(),
            exports: vec![],
            pid_targets: vec![],
            actors: too_many_actors,
        };
        assert!(invalid_bundle.encode().is_err());
    }
}

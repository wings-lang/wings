#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "linux", target_arch = "aarch64", target_env = "gnu")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use wings_abi::{SCALAR_ABI_VERSION, ValueType, host_target};
use wings_artifact::{
    ArtifactManifest, FORMAT_VERSION, Handler, MAX_BUNDLE_ACTORS, MAX_MANIFEST_BYTES, Manifest,
    direct_handler_symbol, direct_meta_symbol, handler_symbol, initializer_symbol,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-artifact-bundle-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn read_json(&self, value: &Value) -> Result<ArtifactManifest, String> {
        fs::write(
            self.path().join("manifest.json"),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
        ArtifactManifest::read(self.path())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}

fn actor(name: &str) -> Manifest {
    Manifest {
        schemas: wings_abi::TypeSchemas::default(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target().unwrap().into(),
        process: name.into(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Step".into(),
            kind: wings_abi::HandlerKind::Message,
            parameters: vec![],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        }],
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    }
}

fn bundle() -> ArtifactManifest {
    ArtifactManifest {
        http_route: None,
        rpc: None,
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target().unwrap().into(),
        entry: "Main".into(),
        exports: vec![("Main".into(), "Main".into())],
        pid_targets: Some(vec![]),
        actors: vec![actor("Main")],
    }
}

#[test]
fn route_indices_are_validated_again_when_decoding() {
    let mut sample = bundle();
    let lookup = &mut sample.actors[0].handlers[0];
    lookup.kind = wings_abi::HandlerKind::Request;
    lookup.reply = Some(ValueType::Pid);
    lookup.parameters.push(("key".into(), ValueType::Int));
    let mut target = actor("Child");
    target.handlers[0].kind = wings_abi::HandlerKind::Request;
    target.handlers[0].reply = Some(ValueType::Int);
    sample.actors.push(target);
    sample.exports.push(("Public".into(), "Child".into()));
    sample
        .pid_targets
        .as_mut()
        .unwrap()
        .push(("Step".into(), "Child".into()));
    assert!(sample.compile_route("Step:Child:Step").is_err());
    sample.http_route = Some(sample.compile_route("Step:Public:Step").unwrap());
    let bytes = sample.encode().unwrap();
    ArtifactManifest::decode(&bytes).unwrap();
    for (key, value) in [
        ("lookup", json!(5)),
        ("target", json!(0)),
        ("actions", json!([1])),
        ("actions", json!([0, 0])),
    ] {
        let mut altered: Value = serde_json::from_slice(&bytes).unwrap();
        altered["http_route"][key] = value;
        assert!(ArtifactManifest::decode(&serde_json::to_vec(&altered).unwrap()).is_err());
    }
    let mut altered: Value = serde_json::from_slice(&bytes).unwrap();
    altered["pid_targets"] = json!([]);
    assert!(ArtifactManifest::decode(&serde_json::to_vec(&altered).unwrap()).is_err());
}

#[test]
fn single_actor_manifest_allows_unrestricted_pid_targets_while_multi_actor_requires_explicit() {
    let single = ArtifactManifest::single(actor("Solo"));
    assert!(single.pid_targets.is_none());
    let encoded = single.encode().unwrap();
    let decoded = ArtifactManifest::decode(&encoded).unwrap();
    assert!(decoded.pid_targets.is_none());
    assert_eq!(decoded.actors.len(), 1);
    assert_eq!(decoded.entry, "Solo");

    let mut multi = single;
    multi.actors.push(actor("Worker"));
    rejects(&multi, "explicit pid_targets");
    multi.pid_targets = Some(vec![]);
    multi.validate().unwrap();
}

#[test]
fn rpc_allowlist_and_http_route_reject_private_handlers() {
    let mut sample = bundle();
    sample.actors[0].handlers[0].public = false;
    assert!(sample.compile_rpc(&["Step".into()]).is_err());
    sample.rpc = Some(vec![0]);
    rejects(&sample, "public non-system entry handlers");
    sample.rpc = None;

    sample.actors[0].handlers[0].public = true;
    sample.rpc = Some(sample.compile_rpc(&["Step".into()]).unwrap());
    sample.validate().unwrap();
    assert!(sample.compile_rpc(&["Step".into(), "Step".into()]).is_err());
    assert!(sample.compile_rpc(&["Missing".into()]).is_err());

    let lookup = &mut sample.actors[0].handlers[0];
    lookup.kind = wings_abi::HandlerKind::Request;
    lookup.reply = Some(ValueType::Pid);
    lookup.parameters.push(("key".into(), ValueType::Int));
    let mut target = actor("Child");
    target.handlers[0].kind = wings_abi::HandlerKind::Request;
    target.handlers[0].reply = Some(ValueType::Int);
    target.handlers[0].public = false;
    sample.actors.push(target);
    sample.exports.push(("Public".into(), "Child".into()));
    sample
        .pid_targets
        .as_mut()
        .unwrap()
        .push(("Step".into(), "Child".into()));
    assert!(sample.compile_route("Step:Public:Step").is_err());
    sample.actors[1].handlers[0].public = true;
    sample.http_route = Some(sample.compile_route("Step:Public:Step").unwrap());
    sample.actors[1].handlers[0].public = false;
    assert!(sample.validate().is_err());
}

fn rejects(bundle: &ArtifactManifest, message: &str) {
    let error = bundle.validate().unwrap_err();
    assert!(error.contains(message), "unexpected error: {error}");
}

#[test]
fn embedded_manifest_checks_size_and_abi_before_loading_code() {
    let bytes = bundle().encode().unwrap();
    assert_eq!(
        ArtifactManifest::decode(&bytes).unwrap().entry,
        bundle().entry
    );
    let oversized = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
    assert!(
        ArtifactManifest::decode(&oversized)
            .unwrap_err()
            .contains("512 KiB")
    );
    let mut invalid = bundle();
    invalid.abi += 1;
    let bytes = serde_json::to_vec(&invalid).unwrap();
    assert!(
        ArtifactManifest::decode(&bytes)
            .unwrap_err()
            .contains("ABI")
    );
}

#[test]
fn valid_bundle_round_trips_through_disk_and_encode() {
    let mut pair = bundle();
    pair.actors.push(actor("Worker"));
    pair.validate().unwrap();
    let encoded = pair.encode().unwrap();
    let directory = Directory::new();
    fs::write(directory.path().join("manifest.json"), &encoded).unwrap();
    let decoded = ArtifactManifest::read(directory.path()).unwrap();
    assert_eq!(decoded.encode().unwrap(), encoded);
    assert_eq!(decoded.actors.len(), 2);
    assert_eq!(decoded.entry, "Main");
}

#[test]
fn rejects_format_and_abi_mismatches_and_wrong_targets() {
    for version in [0, FORMAT_VERSION + 1, u32::MAX] {
        let mut wrong_format = bundle();
        wrong_format.format = version;
        rejects(&wrong_format, "unsupported artifact format");
        assert!(wrong_format.encode().is_err());
    }
    for version in [0, SCALAR_ABI_VERSION + 1] {
        let mut wrong_abi = bundle();
        wrong_abi.abi = version;
        rejects(&wrong_abi, "unsupported artifact format");
    }
    let mut foreign = bundle();
    foreign.target = "wasm32-unknown-unknown".into();
    rejects(&foreign, "target does not match");
}

#[test]
fn entry_must_be_a_listed_actor_and_actor_names_must_be_unique() {
    let mut ghost = bundle();
    ghost.actors.push(actor("Worker"));
    ghost.entry = "Ghost".into();
    rejects(&ghost, "entry actor is not listed");

    let mut duplicated = bundle();
    duplicated.actors.push(actor("Main"));
    rejects(&duplicated, "invalid or duplicate actor name");

    for hostile in ["../evil", "a/b", "a\\b", ".hidden", "A.B"] {
        let mut hostile_bundle = bundle();
        hostile_bundle.actors = vec![actor(hostile)];
        hostile_bundle.entry = hostile.into();
        rejects(&hostile_bundle, "invalid or duplicate actor name");
    }
}

#[test]
fn exports_must_be_unique_and_reference_listed_actors() {
    let mut pair = bundle();
    pair.pid_targets
        .as_mut()
        .unwrap()
        .push(("missing".into(), "Main".into()));
    rejects(&pair, "artifact PID target");
    pair.pid_targets.as_mut().unwrap().clear();
    pair.actors.push(actor("Internal"));
    pair.exports.push(("Client".into(), "Internal".into()));
    pair.validate().unwrap();
    pair.exports.push(("Client".into(), "Main".into()));
    rejects(&pair, "duplicate artifact export");
    pair.exports.pop();
    pair.exports[1].1 = "Missing".into();
    rejects(&pair, "unknown actor");
    pair.exports.clear();
    rejects(&pair, "entry must be exported");
}

#[test]
fn actor_count_limits_are_inclusive() {
    let mut maximal = bundle();
    maximal.actors = (0..MAX_BUNDLE_ACTORS)
        .map(|index| actor(&format!("Actor{index}")))
        .collect();
    maximal.entry = "Actor0".into();
    maximal.exports = vec![(maximal.entry.clone(), maximal.entry.clone())];
    maximal.validate().unwrap();
    maximal.actors.push(actor("OneTooMany"));
    rejects(&maximal, "1..=32 actors");

    let mut empty = bundle();
    empty.actors.clear();
    empty.entry = "Main".into();
    rejects(&empty, "1..=32 actors");
}

#[test]
fn invalid_inner_actor_manifests_reject_the_whole_bundle() {
    let mut nested = bundle();
    let mut broken = actor("Worker");
    broken.handlers.push(broken.handlers[0].clone());
    nested.actors.push(broken);
    assert!(
        nested.validate().unwrap_err().contains("duplicate handler"),
        "{}",
        nested.validate().unwrap_err()
    );
    assert!(nested.encode().is_err());
}

#[test]
fn read_applies_validation_and_rejects_malformed_json() {
    let directory = Directory::new();
    assert!(ArtifactManifest::read(directory.path()).is_err());
    for bytes in [
        vec![],
        b"{".to_vec(),
        vec![0xff],
        b"null".to_vec(),
        b"[]".to_vec(),
    ] {
        fs::write(directory.path().join("manifest.json"), bytes).unwrap();
        assert!(ArtifactManifest::read(directory.path()).is_err());
    }
    for field in ["format", "abi", "target", "entry", "exports", "actors"] {
        let mut value = serde_json::to_value(bundle()).unwrap();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            directory
                .read_json(&value)
                .unwrap_err()
                .contains("missing field"),
            "accepted missing {field}"
        );
    }
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["unexpected"] = json!(true);
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("unknown field")
    );
}

#[test]
fn read_rejects_bundles_with_semantic_errors_after_parsing() {
    let directory = Directory::new();
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["entry"] = json!("Ghost");
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("entry actor is not listed")
    );
    let mut value = serde_json::to_value(bundle()).unwrap();
    value["actors"] = json!([value["actors"][0].clone(), value["actors"][0].clone()]);
    assert!(
        directory
            .read_json(&value)
            .unwrap_err()
            .contains("invalid or duplicate actor name")
    );
}

#[test]
fn reader_rejects_non_regular_files_and_missing_directories() {
    let directory = Directory::new();
    let path = directory.path().join("manifest.json");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        ArtifactManifest::read(directory.path()).unwrap_err(),
        "artifact manifest must be a regular file"
    );
    fs::remove_dir(&path).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert_eq!(
        ArtifactManifest::read(directory.path()).unwrap_err(),
        "artifact manifest must be a regular file"
    );
}

#[test]
fn reader_accepts_exact_byte_limit_and_rejects_one_extra_byte() {
    let directory = Directory::new();
    let mut bytes = bundle().encode().unwrap();
    bytes.resize(MAX_MANIFEST_BYTES as usize, b' ');
    fs::write(directory.path().join("manifest.json"), &bytes).unwrap();
    ArtifactManifest::read(directory.path()).unwrap();
    bytes.push(b' ');
    fs::write(directory.path().join("manifest.json"), bytes).unwrap();
    assert!(
        ArtifactManifest::read(directory.path())
            .unwrap_err()
            .contains("exceeds 512 KiB")
    );
}

#[test]
fn bundle_symbols_follow_stable_positional_naming() {
    assert_eq!(initializer_symbol(0), "wings_actor_0_init");
    assert_eq!(initializer_symbol(31), "wings_actor_31_init");
    assert_eq!(handler_symbol(2, 5), "wings_actor_2_handler_5");
    assert_eq!(direct_handler_symbol(0, 0), "wings_actor_0_direct_0");
    assert_eq!(direct_meta_symbol(7), "wings_actor_7_direct_meta");
    assert_eq!(direct_handler_symbol(0, 3), "wings_actor_0_direct_3");
    for symbol in [
        initializer_symbol(1),
        handler_symbol(1, 1),
        direct_handler_symbol(1, 1),
        direct_meta_symbol(1),
    ] {
        assert!(!symbol.contains(['/', '\\', ' ']), "{symbol}");
    }
}

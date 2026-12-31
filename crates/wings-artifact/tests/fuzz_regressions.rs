//! Deterministic regression replay of `fuzz/seeds/artifact` plus hostile manifest/object inputs.

use std::fs;
use std::path::Path;

use wings_abi::{SCALAR_ABI_VERSION, TypeSchemas, ValueType, host_target};
use wings_artifact::{ArtifactManifest, FORMAT_VERSION, Manifest};

fn dummy_manifest() -> ArtifactManifest {
    let target = host_target()
        .unwrap_or("x86_64-unknown-linux-gnu")
        .to_string();
    ArtifactManifest::single(Manifest {
        capabilities: Vec::new(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target,
        process: "FuzzActor".into(),
        state: ValueType::Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        handlers: Vec::new(),
        functions: Vec::new(),
        schemas: TypeSchemas::default(),
        uses_heap: false,
        supervisor: None,
    })
}

fn exercise(data: &[u8], manifest: &ArtifactManifest) {
    let _ = ArtifactManifest::decode(data);
    if let Ok(parsed) = serde_json::from_slice::<Manifest>(data) {
        let _ = parsed.validate();
    }
    let _ = wings_artifact::inspect_object_for_linking(data, manifest);
    let _ = wings_artifact::find_rodata_symbol_file_range(data, "wings_frame_thresholds");
}

#[test]
fn fuzz_seeds_and_hostile_artifacts_never_panic() {
    let manifest = dummy_manifest();
    let seeds_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/artifact");
    if let Ok(entries) = fs::read_dir(&seeds_dir) {
        for entry in entries.flatten() {
            if let Ok(bytes) = fs::read(entry.path()) {
                exercise(&bytes, &manifest);
            }
        }
    }

    let deep_json = format!("{}{}", "[".repeat(512), "]".repeat(512));
    let oversized = vec![b' '; (wings_artifact::MAX_MANIFEST_BYTES as usize) + 16];
    let cases: [&[u8]; 7] = [
        b"",
        b"{}",
        b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01\x00\x00\x00\x00\x01\x00\x00\x00",
        b"{\"format\":13,\"abi\":53,\"target\":\"bad\",\"entry\":\"../x\",\"exports\":[],\"actors\":[]}",
        deep_json.as_bytes(),
        &oversized,
    ];
    for case in cases {
        exercise(case, &manifest);
    }
}

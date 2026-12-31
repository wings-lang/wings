#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use wings_abi::{SCALAR_ABI_VERSION, TypeSchemas, ValueType, host_target};
use wings_artifact::{ArtifactManifest, FORMAT_VERSION, Manifest};

const MAX_FUZZ_BYTES: usize = 512 * 1024;

fn dummy_manifest() -> &'static ArtifactManifest {
    static MANIFEST: OnceLock<ArtifactManifest> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        let target = host_target().unwrap_or("x86_64-unknown-linux-gnu").to_string();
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
    })
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_FUZZ_BYTES {
        return;
    }
    let _ = ArtifactManifest::decode(data);
    if let Ok(manifest) = serde_json::from_slice::<Manifest>(data) {
        let _ = manifest.validate();
    }
    let _ = wings_artifact::inspect_object_for_linking(data, dummy_manifest());
    let _ = wings_artifact::find_rodata_symbol_file_range(data, "wings_frame_thresholds");
});

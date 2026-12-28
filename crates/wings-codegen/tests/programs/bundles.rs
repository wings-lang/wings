use super::*;

#[test]
fn build_app_writes_single_dylib_bundle_with_embedded_actor_manifests() {
    let directory = Directory::new();
    let bundle = directory.0.join("bundle");
    let mut main_program = program();
    main_program.name = "Main".into();
    let mut helper = program();
    helper.name = "Helper".into();
    build_app(&[main_program, helper], &bundle, None).unwrap();
    let manifest = ArtifactManifest::read(&bundle).unwrap();
    assert_eq!(manifest.entry, "Main");
    let actor_names: Vec<&str> = manifest.actors.iter().map(|a| a.process.as_str()).collect();
    assert_eq!(actor_names, vec!["Main", "Helper"]);
    assert!(bundle.join(library_name()).is_file());
    assert!(bundle.join("manifest.json").is_file());
    assert!(!bundle.join("actors").exists());
}

#[test]
fn build_app_uses_last_actor_as_entry_without_main() {
    let directory = Directory::new();
    let bundle = directory.0.join("bundle");
    let mut alpha = program();
    alpha.name = "Alpha".into();
    let mut omega = program();
    omega.name = "Omega".into();
    build_app(&[alpha, omega], &bundle, None).unwrap();
    let manifest = ArtifactManifest::read(&bundle).unwrap();
    assert_eq!(manifest.entry, "Omega");
}

#[test]
fn build_app_rejects_empty_and_oversized_bundles_without_output() {
    let directory = Directory::new();
    let bundle = directory.0.join("empty");
    let error = build_app(&[], &bundle, None).unwrap_err();
    assert!(error.contains("1..=32 actors"), "{error}");
    assert!(!bundle.exists());

    let many: Vec<Program> = (0..33)
        .map(|index| {
            let mut actor = program();
            actor.name = format!("Actor{index}");
            actor
        })
        .collect();
    let bundle = directory.0.join("many");
    let error = build_app(&many, &bundle, None).unwrap_err();
    assert!(error.contains("1..=32 actors"), "{error}");
    assert!(!bundle.exists());
}

#[test]
fn build_app_rejects_duplicate_actor_names_before_writing() {
    let directory = Directory::new();
    let bundle = directory.0.join("dupes");
    let first = program();
    let second = program();
    let error = build_app(&[first, second], &bundle, None).unwrap_err();
    assert!(error.contains("duplicate actor name"), "{error}");
    assert!(!bundle.exists());
}

#[test]
fn build_app_cleans_up_bundle_directory_when_an_actor_fails() {
    let directory = Directory::new();
    let bundle = directory.0.join("partial");
    let mut broken = program();
    broken.name = "Broken".into();
    broken.handlers.push(handler(
        "Bad",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Bool, Operation::Constant(1)),
                instruction(ValueType::Unit, Operation::If(0)),
                int(Operation::Constant(1)),
                int(Operation::EndIf(vec![2])),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 2,
            reply: 4,
        },
    ));
    let mut healthy = program();
    healthy.name = "Main".into();
    let error = build_app(&[broken, healthy], &bundle, None).unwrap_err();
    assert!(!error.is_empty());
    // The whole bundle directory must be rolled back, including the actors
    // subdirectory that was created before the failure.
    assert!(!bundle.exists());
}

#[test]
fn build_app_at_maximum_actor_count() {
    let directory = Directory::new();
    let bundle = directory.0.join("full");
    let actors: Vec<Program> = (0..wings_artifact::MAX_BUNDLE_ACTORS)
        .map(|index| {
            let mut actor = program();
            actor.name = format!("Actor{index}");
            actor
        })
        .collect();
    build_app(&actors, &bundle, None).unwrap();
    let manifest = ArtifactManifest::read(&bundle).unwrap();
    assert_eq!(manifest.actors.len(), 32);
}

#[test]
fn build_app_refuses_existing_bundle_directory() {
    let directory = Directory::new();
    let bundle = directory.0.join("occupied");
    fs::create_dir(&bundle).unwrap();
    fs::write(bundle.join("manifest.json"), b"original").unwrap();
    let error = build_app(&[program()], &bundle, None).unwrap_err();
    assert!(error.contains("create new bundle directory"), "{error}");
    assert_eq!(fs::read(bundle.join("manifest.json")).unwrap(), b"original");
}

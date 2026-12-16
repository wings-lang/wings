use super::*;

#[test]
fn concurrent_writers_publish_once_and_recheck_winner() {
    let temp = tempfile::tempdir().unwrap();
    let data = b"verified archive";
    let hash = archive::hash(data);
    let directory = temp.path();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| publish(directory, &hash, data).unwrap());
        }
    });
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    assert_eq!(archive::read(directory, &hash).unwrap().unwrap(), data);
    fs::write(
        directory.join(format!("{}.tar.gz", archive::digest(&hash).unwrap())),
        b"broken",
    )
    .unwrap();
    assert!(
        publish(directory, &hash, data)
            .unwrap_err()
            .contains("mismatch")
    );
}

#[test]
fn interrupted_fetch_and_changed_manifest_preserve_original() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join(MANIFEST);
    let url =
        "https://github.com/owner/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";
    let manifest = Manifest::new("app".into(), wings_sema::project::PackageKind::App);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.wings"), "actor Main { on run {} }").unwrap();
    let bytes = manifest.encode().unwrap();
    fs::write(&path, &bytes).unwrap();
    let change = Some((false, "lib", url));
    assert!(fetch(root, false, change, |_| Err("interrupted".into())).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let directory = root.join("vendor/sha256");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let lib = Manifest::new("lib".into(), wings_sema::project::PackageKind::Lib)
        .encode()
        .unwrap();
    for (name, content) in [
        ("lib/wings.json", lib.as_slice()),
        ("lib/src/lib.wings", b"pub fn hello() {}".as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        tar.append_data(&mut header, name, content).unwrap();
    }
    let data = tar.into_inner().unwrap().finish().unwrap();
    publish(&directory, &archive::hash(&data), &data).unwrap();
    fetch(root, false, change, |endpoint| {
        assert!(endpoint.starts_with("https://codeload.github.com/owner/lib/tar.gz/"));
        Ok(data.clone())
    })
    .unwrap();
    assert!(fetch(root, false, change, |_| panic!()).is_err());
    assert!(package::replace(root, &bytes, &bytes).is_err());
    fetch(root, false, Some((true, "lib", url)), |_| Ok(data.clone())).unwrap();
    assert!(
        Manifest::read(&path)
            .unwrap()
            .dependencies
            .contains_key("lib")
    );
}

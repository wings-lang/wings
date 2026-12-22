use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MANIFEST: &str = "wings.json";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageKind {
    App,
    Lib,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Dependency {
    Local { path: PathBuf },
    Vendored { vendor: String },
    Remote { url: String, hash: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<semver::Version>,
    pub kind: PackageKind,
    pub wings: String,
    pub entry: PathBuf,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exports: BTreeMap<String, PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "dependencies"
    )]
    pub dependencies: BTreeMap<String, Dependency>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

fn dependencies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Dependency>, D::Error> {
    struct Dependencies;
    impl<'de> serde::de::Visitor<'de> for Dependencies {
        type Value = BTreeMap<String, Dependency>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of dependency aliases to packages")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            while let Some((alias, dependency)) = map.next_entry()? {
                if entries.insert(alias, dependency).is_some() {
                    return Err(serde::de::Error::custom("duplicate dependency alias"));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Dependencies)
}

impl Manifest {
    pub fn new(name: String, kind: PackageKind) -> Self {
        let (entry, start) = match kind {
            PackageKind::App => ("src/main.wings", Some("Main".into())),
            PackageKind::Lib => ("src/lib.wings", None),
        };
        Self {
            name,
            version: (kind == PackageKind::Lib).then(|| semver::Version::new(0, 0, 1)),
            kind,
            wings: env!("CARGO_PKG_VERSION").into(),
            entry: entry.into(),
            exports: BTreeMap::new(),
            start,
            http_route: None,
            rpc: None,
            dependencies: BTreeMap::new(),
            requires: Vec::new(),
        }
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        Self::snapshot(path).map(|(manifest, _)| manifest)
    }

    pub fn snapshot(path: &Path) -> Result<(Self, Vec<u8>), String> {
        let read = || -> Result<_, String> {
            if !path
                .symlink_metadata()
                .map_err(|err| err.to_string())?
                .is_file()
            {
                return Err("expected a regular project manifest".into());
            }
            let mut data = Vec::new();
            fs::File::open(path)
                .map_err(|err| err.to_string())?
                .take(MAX_MANIFEST_BYTES + 1)
                .read_to_end(&mut data)
                .map_err(|err| err.to_string())?;
            Ok((Self::parse(&data)?, data))
        };
        read().map_err(|err| format!("failed to load {}: {err}", path.display()))
    }

    pub(super) fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("manifest exceeds 64 KiB".into());
        }
        let manifest: Self = serde_json::from_slice(data).map_err(|err| err.to_string())?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|err| err.to_string())?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("manifest exceeds 64 KiB".into());
        }
        Ok(bytes)
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        let version = env!("CARGO_PKG_VERSION");
        if self.wings != version {
            return Err(format!(
                "package requires Wings {}, running {version}",
                self.wings
            ));
        }
        if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
            return Err("invalid package name".into());
        }
        if self.entry.is_absolute() || self.entry.extension().is_none_or(|ext| ext != "wings") {
            return Err("entry must be a relative .wings path".into());
        }
        match (self.kind, self.start.as_deref()) {
            (PackageKind::App, Some(name)) if !name.is_empty() => {}
            (PackageKind::Lib, None) => {}
            (PackageKind::App, _) => return Err("app requires a start actor".into()),
            (PackageKind::Lib, _) => return Err("lib cannot declare a start actor".into()),
        }
        if let Some(route) = &self.http_route {
            if self.kind != PackageKind::App
                || route.split(':').count() != 3
                || route.split([':', ',']).any(str::is_empty)
            {
                return Err("http_route requires an app and lookup:Actor:handler,...".into());
            }
        }
        if let Some(rpc) = &self.rpc {
            if self.kind != PackageKind::App {
                return Err("rpc requires an app package".into());
            }
            let mut seen_rpc = std::collections::BTreeSet::new();
            for name in rpc {
                if !wings_syntax::is_valid_identifier(name) || !seen_rpc.insert(name) {
                    return Err(format!("invalid or duplicate rpc handler '{name}'"));
                }
            }
        }
        for (alias, path) in &self.exports {
            if self.kind != PackageKind::Lib
                || alias.is_empty()
                || !alias
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                || path.is_absolute()
                || path.extension().is_none_or(|ext| ext != "wings")
            {
                return Err(format!("invalid library export '{alias}'"));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for name in &self.requires {
            if !super::valid_capability(name) || !seen.insert(name) {
                return Err(format!(
                    "invalid or duplicate capability '{name}' in requires"
                ));
            }
        }
        for (alias, dependency) in &self.dependencies {
            if alias.is_empty()
                || !alias
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(format!("invalid dependency alias '{alias}'"));
            }
            match dependency {
                Dependency::Vendored { vendor } => {
                    super::archive::digest(vendor).map_err(|err| format!("@{alias}: {err}"))?;
                }
                Dependency::Local { path } => {
                    if path.is_absolute() || path.as_os_str().is_empty() {
                        return Err(format!("@{alias} requires a relative package directory"));
                    }
                }
                Dependency::Remote { url, hash } => {
                    super::archive::endpoint(url).map_err(|err| format!("@{alias}: {err}"))?;
                    super::archive::digest(hash).map_err(|err| format!("@{alias}: {err}"))?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_version_is_independent_of_toolchain() {
        let library = Manifest::new("client".into(), PackageKind::Lib);
        let encoded = library.encode().unwrap();
        let parsed = Manifest::parse(&encoded).unwrap();
        assert_eq!(parsed.version.unwrap().to_string(), "0.0.1");
        assert_eq!(parsed.wings, env!("CARGO_PKG_VERSION"));
        let mut json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        json["version"] = "1.x".into();
        assert!(Manifest::parse(&serde_json::to_vec(&json).unwrap()).is_err());
    }
}

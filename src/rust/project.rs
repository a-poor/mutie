use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "ScopeRecord")]
pub struct ExecutionScope {
    pub package: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<super::workspace::WorkspaceScope>,
    pub targets: Vec<ProductionTarget>,
    // Reports lacking this evidence remain inspectable, but cannot validate a rerun.
    pub manifest_fingerprint: Option<String>,
    pub lockfile_fingerprint: String,
    pub default_features: bool,
    pub test_scope: String,
    pub profile: String,
    pub rustc: Option<String>,
    pub cargo: Option<String>,
    pub discovery_exclusions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub build_scripts: Vec<super::build_script::Script>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_inputs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_outputs: Option<super::build_script::Outputs>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub inactive_target_flags: BTreeMap<String, Vec<String>>,
}

// Accept the original single-binary report shape without emitting it in new reports.
#[derive(Deserialize)]
struct ScopeRecord {
    package: String,
    workspace: Option<super::workspace::WorkspaceScope>,
    targets: Option<Vec<ProductionTarget>>,
    binary: Option<String>,
    source: Option<PathBuf>,
    edition: Option<String>,
    // Reports lacking this evidence remain inspectable, but cannot validate a rerun.
    manifest_fingerprint: Option<String>,
    lockfile_fingerprint: String,
    default_features: bool,
    test_scope: String,
    profile: String,
    rustc: Option<String>,
    cargo: Option<String>,
    discovery_exclusions: Vec<String>,
    #[serde(default)]
    build_scripts: Vec<super::build_script::Script>,
    build_inputs: Option<String>,
    build_outputs: Option<super::build_script::Outputs>,
    #[serde(default)]
    inactive_target_flags: BTreeMap<String, Vec<String>>,
}

impl TryFrom<ScopeRecord> for ExecutionScope {
    type Error = anyhow::Error;

    fn try_from(record: ScopeRecord) -> Result<Self> {
        let targets = match (record.targets, record.binary, record.source, record.edition) {
            (Some(targets), None, None, None) => targets,
            (None, Some(name), Some(source), Some(edition)) => vec![ProductionTarget {
                kind: TargetKind::Bin,
                name,
                source,
                edition,
            }],
            _ => anyhow::bail!("Rust report requires one unambiguous target identity"),
        };
        if let Some(workspace) = &record.workspace {
            workspace.validate()?;
            ensure!(
                targets.is_empty(),
                "workspace targets must be recorded per member"
            );
        } else {
            validate_targets(&targets)?;
        }
        super::build_script::validate(
            &record.build_scripts,
            record.build_inputs.as_deref(),
            record.build_outputs.as_ref(),
        )?;
        Ok(Self {
            build_scripts: record.build_scripts,
            build_inputs: record.build_inputs,
            build_outputs: record.build_outputs,
            inactive_target_flags: record.inactive_target_flags,
            workspace: record.workspace,
            targets,
            package: record.package,
            manifest_fingerprint: record.manifest_fingerprint,
            lockfile_fingerprint: record.lockfile_fingerprint,
            default_features: record.default_features,
            test_scope: record.test_scope,
            profile: record.profile,
            rustc: record.rustc,
            cargo: record.cargo,
            discovery_exclusions: record.discovery_exclusions,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Bin,
    Lib,
}

impl TargetKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bin => "binary",
            Self::Lib => "library",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProductionTarget {
    pub kind: TargetKind,
    pub name: String,
    pub source: PathBuf,
    pub edition: String,
}

pub(super) fn validate_targets(targets: &[ProductionTarget]) -> Result<()> {
    ensure!(!targets.is_empty(), "Rust target inventory is empty");
    ensure!(
        targets
            .iter()
            .filter(|target| target.kind == TargetKind::Lib)
            .count()
            <= 1,
        "duplicate Rust library target"
    );
    let mut binaries = BTreeSet::new();
    for target in targets {
        ensure!(
            target.kind == TargetKind::Lib || binaries.insert(&target.name),
            "duplicate Rust binary target"
        );
        ensure!(!target.name.is_empty(), "Rust target name is empty");
        ensure!(
            matches!(target.edition.as_str(), "2015" | "2018" | "2021" | "2024"),
            "unsupported Rust target edition"
        );
        ensure!(
            !target.source.as_os_str().is_empty()
                && target
                    .source
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Rust target source must be a relative path without traversal"
        );
    }
    ensure!(
        targets.windows(2).all(|pair| pair[0] < pair[1]),
        "Rust target inventory is not sorted"
    );
    Ok(())
}

impl ExecutionScope {
    pub fn validate_inactive_targets(&self) -> Result<()> {
        if self.inactive_target_flags.is_empty() {
            return Ok(());
        }
        let host = self
            .rustc
            .as_deref()
            .and_then(|v| v.lines().find_map(|line| line.strip_prefix("host: ")))
            .context("Rust toolchain lacks host identity for inactive target configuration")?;
        ensure!(
            !self.inactive_target_flags.contains_key(host),
            "active Cargo target rustflags are not supported: {host}"
        );
        Ok(())
    }
    pub fn package_directories(&self) -> Vec<PathBuf> {
        self.workspace
            .as_ref()
            .map(|workspace| {
                workspace
                    .members
                    .iter()
                    .filter(|member| workspace.selected.contains(&member.name))
                    .map(|member| member.directory.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn test_command(&self) -> Vec<&'static str> {
        std::iter::once("cargo")
            .chain(super::TEST_ARGS.iter().copied())
            .chain(self.workspace.is_some().then_some("--workspace"))
            .collect()
    }
    pub fn entries(&self) -> Vec<PathBuf> {
        if let Some(workspace) = &self.workspace {
            workspace
                .members
                .iter()
                .filter(|member| workspace.selected.contains(&member.name))
                .flat_map(|member| {
                    member
                        .targets
                        .iter()
                        .map(|target| member.directory.join(&target.source))
                })
                .collect()
        } else {
            self.targets
                .iter()
                .map(|target| target.source.clone())
                .collect()
        }
    }

    pub fn validate_rerun_record(&self) -> Result<()> {
        self.validate_inactive_targets()?;
        ensure!(
            self.build_scripts.is_empty()
                || (self.build_inputs.is_some() && self.build_outputs.is_some()),
            "saved Rust run lacks build-script input/output identity; start a fresh scan"
        );
        ensure!(
            self.manifest_fingerprint
                .as_ref()
                .is_some_and(|s| !s.is_empty())
                && self.rustc.as_ref().is_some_and(|s| !s.is_empty())
                && self.cargo.as_ref().is_some_and(|s| !s.is_empty()),
            "saved Rust run lacks manifest or toolchain identity; start a fresh scan before rerunning"
        );
        Ok(())
    }

    pub fn validate_rerun(&self, current: &Self) -> Result<()> {
        self.validate_rerun_record()?;
        for (matches, setting) in [
            (self.package == current.package, "package"),
            (
                self.workspace == current.workspace,
                "workspace membership, selection or manifests",
            ),
            (self.targets == current.targets, "production targets"),
            (
                self.manifest_fingerprint == current.manifest_fingerprint,
                "Cargo.toml fingerprint",
            ),
            (
                self.lockfile_fingerprint == current.lockfile_fingerprint,
                "Cargo.lock fingerprint",
            ),
            (
                self.default_features == current.default_features,
                "features",
            ),
            (self.test_scope == current.test_scope, "test scope"),
            (self.profile == current.profile, "profile"),
            (self.rustc == current.rustc, "rustc toolchain"),
            (self.cargo == current.cargo, "Cargo toolchain"),
            (
                self.inactive_target_flags == current.inactive_target_flags,
                "inactive target configuration",
            ),
            (self.build_scripts == current.build_scripts, "build scripts"),
            (
                self.build_inputs == current.build_inputs,
                "build-script inputs",
            ),
            (
                current.build_outputs.is_none() || self.build_outputs == current.build_outputs,
                "build-script outputs",
            ),
        ] {
            ensure!(
                matches,
                "Rust rerun {setting} changed; start a fresh scan; no mutations were run"
            );
        }
        // Discovery exclusions are diagnostics, not execution settings. Tests
        // and unselected files may change; selected identities are checked later.
        Ok(())
    }
}

pub struct Project {
    pub scope: ExecutionScope,
    pub excluded: Vec<PathBuf>,
}

impl Project {
    #[cfg(test)]
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_selected(root, &[])
    }

    pub fn load_selected(root: &Path, selected: &[String]) -> Result<Self> {
        ensure!(cfg!(unix), "Rust support requires a Unix host");
        let manifest = read_manifest(&root.join("Cargo.toml"))?;
        if manifest.get("workspace").is_some() {
            return super::workspace::load(root, manifest, selected);
        }
        let project = Self::load_manifest(root, &manifest, None)?;
        ensure!(
            selected.is_empty() || selected == [project.scope.package.clone()],
            "unknown Rust package selection"
        );
        Ok(project)
    }

    pub(super) fn load_manifest(
        root: &Path,
        manifest: &toml::Value,
        workspace_root: Option<&Path>,
    ) -> Result<Self> {
        let package = manifest
            .get("package")
            .context("Rust requires one package, not a virtual workspace")?;
        let name = package
            .get("name")
            .and_then(toml::Value::as_str)
            .context("Cargo package.name must be a string")?;
        ensure!(
            workspace_root.is_some() || package.get("workspace").is_none(),
            "enclosing Cargo workspaces are not supported yet"
        );
        let build_scripts = super::build_script::load(root, package, name)?;
        ensure!(
            manifest.get("patch").is_none() && manifest.get("replace").is_none(),
            "Cargo dependency overrides are not supported yet"
        );
        validate_profiles(manifest)?;
        if workspace_root.is_none() {
            validate_dependencies(manifest)?;
        }
        if workspace_root.is_none() {
            for ancestor in root.ancestors().skip(1) {
                let path = ancestor.join("Cargo.toml");
                if path.is_file() {
                    ensure!(
                        read_manifest(&path)?.get("workspace").is_none(),
                        "package belongs to an enclosing workspace; run from its root and select members with [rust].packages"
                    );
                }
            }
        }
        for kind in ["bin", "test", "example", "bench"] {
            if let Some(targets) = manifest.get(kind).and_then(toml::Value::as_array) {
                for target in targets {
                    if matches!(kind, "example" | "bench") {
                        ensure!(
                            target
                                .get("test")
                                .is_none_or(|v| v.as_bool() == Some(false)),
                            "examples and benchmarks enabled as tests require separate support"
                        );
                        continue;
                    }
                    ensure!(
                        target
                            .get("harness")
                            .is_none_or(|v| v.as_bool() == Some(true))
                            && target.get("test").is_none_or(|v| v.as_bool() == Some(true)),
                        "Rust targets require the standard enabled test harness"
                    );
                    ensure!(
                        target.get("required-features").is_none(),
                        "feature-gated Cargo targets are not supported yet"
                    );
                }
            }
        }
        let targets = production_targets(root, manifest, package, name)?;
        let lock_root = workspace_root.unwrap_or(root);
        let lock = inside(lock_root, &lock_root.join("Cargo.lock"))
            .context("Rust requires a checked-in usable Cargo.lock")?;
        let mut excluded = BTreeSet::from([root.join("target")]);
        validate_environment(root, &mut excluded)?;
        let mut configs = BTreeSet::new();
        let mut inactive_target_flags = BTreeMap::<String, Vec<String>>::new();
        for ancestor in root.ancestors() {
            for name in ["rust-toolchain", "rust-toolchain.toml"] {
                let path = ancestor.join(name);
                if path.exists() {
                    // Cargo runs from the copied project root, so only its own
                    // override is selected there; rustc/cargo versions are recorded.
                    ensure!(
                        ancestor == lock_root,
                        "Rust toolchain file outside the project root would not apply to isolated copies: {}",
                        path.display()
                    );
                    validate_toolchain_file(&path)?;
                }
            }
            configs.insert(ancestor.join(".cargo/config"));
            configs.insert(ancestor.join(".cargo/config.toml"));
        }
        if let Some(home) = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cargo")))
        {
            configs.insert(home.join("config"));
            configs.insert(home.join("config.toml"));
        }
        for path in configs.into_iter().filter(|p| p.is_file()) {
            let config = read_manifest(&path)?;
            for (key, value) in config.as_table().context("invalid Cargo config")? {
                match key.as_str() {
                    // Aliases cannot shadow the built-in commands Mutie invokes.
                    "net" | "term" | "alias" => {}
                    "target" => {
                        for (triple, options) in
                            value.as_table().context("invalid Cargo target config")?
                        {
                            ensure!(
                                triple.contains('-')
                                    && triple
                                        .bytes()
                                        .all(|b| b.is_ascii_alphanumeric()
                                            || matches!(b, b'-' | b'_')),
                                "only explicit inactive Cargo target triples are supported"
                            );
                            let options =
                                options.as_table().context("invalid Cargo target options")?;
                            ensure!(
                                options.len() == 1 && options.contains_key("rustflags"),
                                "only inactive target rustflags are supported"
                            );
                            let flags = options["rustflags"]
                                .as_array()
                                .context("inactive target rustflags must be an array")?;
                            for flag in flags {
                                inactive_target_flags
                                    .entry(triple.clone())
                                    .or_default()
                                    .push(
                                        flag.as_str()
                                            .context("target rustflag must be a string")?
                                            .to_owned(),
                                    );
                            }
                        }
                    }
                    "build" => {
                        for (key, value) in
                            value.as_table().context("invalid Cargo build config")?
                        {
                            ensure!(
                                matches!(key.as_str(), "target-dir" | "build-dir"),
                                "unsupported Cargo setting build.{key} in {}",
                                path.display()
                            );
                            let value = value
                                .as_str()
                                .context("Cargo artifact directory must be a string")?;
                            ensure!(
                                !value.contains(['{', '}']),
                                "templated Cargo artifact paths are not supported yet"
                            );
                            let base = path
                                .parent()
                                .and_then(Path::parent)
                                .context("invalid Cargo config path")?;
                            excluded.insert(crate::config::resolve_output_path(&base.join(value))?);
                        }
                    }
                    _ => anyhow::bail!(
                        "unsupported Cargo configuration section {key} in {}",
                        path.display()
                    ),
                }
            }
        }
        for path in &excluded {
            ensure!(
                !root.starts_with(path),
                "Cargo artifact directory overlaps project root: {}",
                path.display()
            );
            // A conventional artifact directory can be inside the root; never
            // silently exclude the selected source or manifest/lockfile.
            for input in targets
                .iter()
                .map(|target| target.source.as_path())
                .chain([Path::new("Cargo.toml"), &lock])
            {
                ensure!(
                    !root.join(input).starts_with(path),
                    "Cargo artifact directory overlaps source input: {}",
                    path.display()
                );
            }
            ensure!(
                !path.starts_with(root) || path.starts_with(root.join("target")),
                "Cargo artifact directory overlaps possible source/test inputs: {}; use target/ or a directory outside the project",
                path.display()
            );
        }
        let test_scope = if targets.iter().any(|target| target.kind == TargetKind::Lib) {
            "library/binary unit and integration tests; doctests and ignored tests excluded"
        } else {
            // Preserve the execution identity of existing binary-only reports.
            "binary unit and integration tests; ignored tests excluded"
        };
        Ok(Self {
            scope: ExecutionScope {
                package: name.into(),
                workspace: None,
                targets,
                manifest_fingerprint: Some(format!(
                    "sha256:{:x}",
                    Sha256::digest(fs::read(root.join("Cargo.toml"))?)
                )),
                lockfile_fingerprint: format!(
                    "sha256:{:x}",
                    Sha256::digest(fs::read(lock_root.join(lock))?)
                ),
                default_features: true,
                test_scope: test_scope.into(),
                profile: "test".into(),
                rustc: None,
                cargo: None,
                discovery_exclusions: Vec::new(),
                build_scripts,
                build_inputs: None,
                build_outputs: None,
                inactive_target_flags,
            },
            excluded: excluded.into_iter().collect(),
        })
    }

    pub fn validate_metadata(&self, root: &Path, value: &serde_json::Value) -> Result<()> {
        if let Some(workspace) = &self.scope.workspace {
            return super::workspace::validate_metadata(
                root,
                workspace,
                &self.scope.build_scripts,
                value,
            );
        }
        let members = value["workspace_members"]
            .as_array()
            .context("Cargo metadata has no workspace members")?;
        let packages = value["packages"]
            .as_array()
            .context("Cargo metadata has no packages")?;
        ensure!(
            members.len() == 1 && packages.len() == 1,
            "initial Rust support requires one Cargo package"
        );
        ensure!(
            value["workspace_root"].as_str().map(Path::new) == Some(root),
            "Cargo resolved a workspace outside the snapshot"
        );
        let package = &packages[0];
        ensure!(
            package["name"].as_str() == Some(&self.scope.package) && members[0] == package["id"],
            "Cargo package identity differs from the selected manifest"
        );
        ensure!(
            package["manifest_path"].as_str().map(Path::new)
                == Some(root.join("Cargo.toml").as_path()),
            "Cargo manifest escaped the snapshot"
        );
        validate_package_metadata(
            root,
            package,
            &self.scope.targets,
            &self.excluded,
            self.scope.build_scripts.first(),
        )
    }
}

pub(super) fn validate_package_metadata(
    root: &Path,
    package: &serde_json::Value,
    expected: &[ProductionTarget],
    excluded: &[PathBuf],
    script: Option<&super::build_script::Script>,
) -> Result<()> {
    let mut targets = Vec::new();
    let mut found_script = false;
    for target in package["targets"]
        .as_array()
        .context("Cargo metadata has no targets")?
    {
        let kind = target["kind"]
            .as_array()
            .context("Cargo target has no kind")?;
        if kind.len() == 1 && kind[0] == "custom-build" {
            let expected = script.context("Cargo discovered an unexpected build script")?;
            ensure!(
                !found_script
                    && target["crate_types"] == serde_json::json!(["bin"])
                    && target["src_path"].as_str().map(Path::new)
                        == Some(root.join(&expected.path).as_path()),
                "Cargo build script differs from the selected manifest"
            );
            found_script = true;
            continue;
        }
        if kind.len() == 1 && matches!(kind[0].as_str(), Some("bench" | "example")) {
            ensure!(
                target["test"] == false,
                "examples and benchmarks enabled as tests require separate support"
            );
            inside(
                root,
                Path::new(
                    target["src_path"]
                        .as_str()
                        .context("Cargo target has no source")?,
                ),
            )?;
            continue;
        }
        ensure!(
            kind.len() == 1 && matches!(kind[0].as_str(), Some("bin" | "test" | "lib" | "rlib")),
            "only ordinary libraries, binaries and integration tests are supported Rust targets"
        );
        ensure!(target["test"] == true, "Rust targets must enable tests");
        let path = inside(
            root,
            Path::new(
                target["src_path"]
                    .as_str()
                    .context("Cargo target has no source")?,
            ),
        )?;
        ensure!(
            !excluded
                .iter()
                .filter_map(|p| p.strip_prefix(root).ok())
                .any(|p| path.starts_with(p)),
            "Cargo target lies inside an excluded artifact directory"
        );
        if kind[0] != "test" {
            ensure!(
                target["crate_types"] == target["kind"],
                "unsupported Cargo production crate type"
            );
            targets.push(ProductionTarget {
                kind: if kind[0] == "bin" {
                    TargetKind::Bin
                } else {
                    TargetKind::Lib
                },
                name: target["name"]
                    .as_str()
                    .context("Cargo target has no name")?
                    .into(),
                source: path,
                edition: target["edition"]
                    .as_str()
                    .context("Cargo target has no edition")?
                    .into(),
            });
        }
    }
    targets.sort();
    ensure!(
        found_script == script.is_some(),
        "Cargo build-script inventory changed"
    );
    validate_targets(&targets)?;
    ensure!(
        targets == expected,
        "Cargo production targets differ from the selected manifest"
    );
    Ok(())
}

fn production_targets(
    root: &Path,
    manifest: &toml::Value,
    package: &toml::Value,
    package_name: &str,
) -> Result<Vec<ProductionTarget>> {
    let mut targets = Vec::new();
    let empty = toml::Value::Table(Default::default());
    let edition = |target: &toml::Value| -> Result<String> {
        Ok(target
            .get("edition")
            .or_else(|| package.get("edition"))
            .map(|value| {
                value
                    .as_str()
                    .context("inherited Cargo editions are not supported yet")
            })
            .transpose()?
            .unwrap_or("2015")
            .into())
    };
    let string = |target: &toml::Value, key: &str| -> Result<Option<String>> {
        target
            .get(key)
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("Cargo target {key} must be a string"))
            })
            .transpose()
    };
    if manifest.get("lib").is_some()
        || (package.get("autolib").and_then(toml::Value::as_bool) != Some(false)
            && root.join("src/lib.rs").is_file())
    {
        let library = manifest.get("lib").unwrap_or(&empty);
        ensure!(library.as_table().is_some(), "Cargo lib must be a table");
        ensure!(
            library
                .get("proc-macro")
                .is_none_or(|v| v.as_bool() == Some(false)),
            "Rust proc macros are not supported yet"
        );
        ensure!(
            library
                .get("crate-type")
                .is_none_or(|v| v
                    .as_array()
                    .is_some_and(|types| types.len() == 1
                        && matches!(types[0].as_str(), Some("lib" | "rlib")))),
            "only ordinary lib/rlib crate types are supported"
        );
        ensure!(
            library
                .get("harness")
                .is_none_or(|v| v.as_bool() == Some(true))
                && library
                    .get("test")
                    .is_none_or(|v| v.as_bool() == Some(true)),
            "Rust targets require the standard enabled test harness"
        );
        ensure!(
            library.get("required-features").is_none(),
            "feature-gated Cargo targets are not supported yet"
        );
        targets.push(ProductionTarget {
            kind: TargetKind::Lib,
            name: string(library, "name")?.unwrap_or_else(|| package_name.replace('-', "_")),
            source: inside(
                root,
                &root.join(string(library, "path")?.unwrap_or_else(|| "src/lib.rs".into())),
            )?,
            edition: edition(library)?,
        });
    }
    let mut binaries = std::collections::BTreeMap::new();
    {
        if root.join("src/main.rs").is_file() {
            binaries.insert(package_name.to_owned(), PathBuf::from("src/main.rs"));
        }
        let directory = root.join("src/bin");
        if directory.is_dir() {
            for entry in fs::read_dir(directory)? {
                let path = entry?.path();
                let candidate = if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
                    Some((path.file_stem(), path.clone()))
                } else if path.is_dir() && path.join("main.rs").is_file() {
                    Some((path.file_name(), path.join("main.rs")))
                } else {
                    None
                };
                if let Some((name, path)) = candidate {
                    let name = name
                        .and_then(|n| n.to_str())
                        .context("Cargo binary name is not UTF-8")?;
                    ensure!(
                        binaries
                            .insert(name.to_owned(), path.strip_prefix(root)?.to_owned())
                            .is_none(),
                        "ambiguous automatic Cargo binary target {name}"
                    );
                }
            }
        }
    }
    let mut explicit_names = BTreeSet::new();
    if let Some(bins) = manifest.get("bin") {
        for binary in bins.as_array().context("Cargo bin must be an array")? {
            let name = string(binary, "name")?.context("explicit Cargo binary requires a name")?;
            ensure!(
                explicit_names.insert(name.clone()),
                "duplicate Cargo binary target {name}"
            );
            let path = string(binary, "path")?
                .map(PathBuf::from)
                .or_else(|| binaries.get(&name).cloned())
                .context(
                    "explicit Cargo binary requires a path when not automatically discovered",
                )?;
            let source = inside(root, &root.join(path))?;
            binaries.remove(&name);
            binaries.retain(|_, candidate| {
                root.join(candidate).canonicalize().ok() != Some(root.join(&source))
            });
            targets.push(ProductionTarget {
                kind: TargetKind::Bin,
                name,
                source,
                edition: edition(binary)?,
            });
        }
    }
    if package.get("autobins").and_then(toml::Value::as_bool) == Some(false) {
        binaries.clear();
    }
    for (name, source) in binaries {
        targets.push(ProductionTarget {
            kind: TargetKind::Bin,
            name,
            source: inside(root, &root.join(source))?,
            edition: edition(&empty)?,
        });
    }
    targets.sort();
    validate_targets(&targets)?;
    Ok(targets)
}

pub fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let physical = path
        .canonicalize()
        .with_context(|| format!("opening Rust input {}", path.display()))?;
    Ok(physical
        .strip_prefix(root)
        .with_context(|| format!("Rust input {} is outside the project", path.display()))?
        .to_owned())
}

pub(super) fn read_manifest(path: &Path) -> Result<toml::Value> {
    toml::from_str(
        &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("parsing {}", path.display()))
}

pub(super) fn validate_profiles(manifest: &toml::Value) -> Result<()> {
    if let Some(profiles) = manifest.get("profile") {
        let profiles = profiles
            .as_table()
            .context("Cargo profiles must be tables")?;
        // Dev/test settings apply equally to the baseline and every mutation, and
        // the manifest fingerprint binds them to saved runs.
        for name in profiles.keys() {
            let mut next = name.as_str();
            let mut visited = BTreeSet::new();
            while !matches!(next, "dev" | "test" | "release" | "bench") {
                ensure!(visited.insert(next), "cyclic Cargo profile inheritance");
                next = profiles
                    .get(next)
                    .and_then(|p| p.get("inherits"))
                    .and_then(toml::Value::as_str)
                    .context("custom Cargo profiles must inherit a built-in profile")?;
            }
        }
    }
    Ok(())
}

fn validate_toolchain_file(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let custom = match toml::from_str::<toml::Value>(&text) {
        Ok(value) => value
            .get("toolchain")
            .and_then(toml::Value::as_table)
            .with_context(|| format!("{} requires a [toolchain] table", path.display()))?
            .contains_key("path"),
        // The legacy file is a bare channel name; a path selects a local toolchain.
        Err(error) => {
            let channel = text.trim();
            ensure!(
                path.file_name()
                    .is_some_and(|name| name == "rust-toolchain")
                    && !channel.is_empty()
                    && !channel.contains(char::is_whitespace),
                "parsing {}: {error}",
                path.display()
            );
            channel.contains(['/', '\\'])
        }
    };
    ensure!(
        !custom,
        "custom toolchain paths are not supported: {}",
        path.display()
    );
    Ok(())
}

fn validate_dependencies(value: &toml::Value) -> Result<()> {
    if let Some(table) = value.as_table() {
        for (key, value) in table {
            if matches!(
                key.as_str(),
                "dependencies" | "dev-dependencies" | "build-dependencies"
            ) {
                for dependency in value
                    .as_table()
                    .context("invalid Cargo dependency table")?
                    .values()
                {
                    // Git revisions are pinned by the fingerprinted lockfile and --locked.
                    ensure!(
                        dependency.get("path").is_none() && dependency.get("workspace").is_none(),
                        "Rust local and inherited dependencies require a workspace"
                    );
                }
            } else if key == "target" {
                for target in value
                    .as_table()
                    .context("invalid Cargo target dependency table")?
                    .values()
                {
                    validate_dependencies(target)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_environment(root: &Path, excluded: &mut BTreeSet<PathBuf>) -> Result<()> {
    for (key, value) in std::env::vars_os().filter(|(_, v)| !v.is_empty()) {
        let Some(key) = key.to_str() else { continue };
        if matches!(
            key,
            "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" | "CARGO_BUILD_BUILD_DIR"
        ) {
            let base = std::env::current_dir()?;
            excluded.insert(crate::config::resolve_output_path(&base.join(value))?);
        } else {
            ensure!(
                !matches!(
                    key,
                    "RUSTFLAGS"
                        | "RUSTDOCFLAGS"
                        | "CARGO_ENCODED_RUSTFLAGS"
                        | "CARGO_ENCODED_RUSTDOCFLAGS"
                        | "RUSTC"
                        | "RUSTDOC"
                        | "RUSTC_WRAPPER"
                        | "RUSTC_WORKSPACE_WRAPPER"
                        | "CARGO_BUILD_TARGET"
                        | "CARGO_BUILD_RUSTC"
                        | "CARGO_BUILD_RUSTDOC"
                        | "CARGO_BUILD_RUSTC_WRAPPER"
                        | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                        | "CARGO_BUILD_RUSTFLAGS"
                        | "CARGO_BUILD_RUSTDOCFLAGS"
                ) && !key.starts_with("CARGO_PROFILE_")
                    && !(key.starts_with("CARGO_TARGET_")
                        && (key.ends_with("_RUNNER")
                            || key.ends_with("_RUSTFLAGS")
                            || key.ends_with("_LINKER"))),
                "unsupported Rust execution override {key}"
            );
        }
    }
    // Resolve the conventional directory too, including existing internal links.
    excluded.insert(crate::config::resolve_output_path(&root.join("target"))?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_accept_dev_and_test_settings_but_require_a_built_in_ancestor() -> Result<()> {
        validate_profiles(&toml::from_str(
            "[profile.release]\ndebug=1\n[profile.release-lto]\ninherits='release'\nlto='fat'\n[profile.deb]\ninherits='release-lto'\n",
        )?)?;
        for text in [
            "[profile.test]\nopt-level=1",
            "[profile.dev.package.sha2]\nopt-level=3",
            "[profile.fast]\ninherits='dev'",
        ] {
            validate_profiles(&toml::from_str(text)?)?;
        }
        for text in [
            "[profile.fast]\ninherits='missing'",
            "[profile.a]\ninherits='b'\n[profile.b]\ninherits='a'",
            "[profile.a]\nopt-level=3",
        ] {
            assert!(validate_profiles(&toml::from_str(text)?).is_err(), "{text}");
        }
        Ok(())
    }

    #[test]
    fn target_configuration_requires_an_explicit_inactive_host() -> Result<()> {
        let temp = fixture("")?;
        fs::create_dir(temp.path().join(".cargo"))?;
        let config = temp.path().join(".cargo/config.toml");
        fs::write(
            &config,
            "[target.x86_64-pc-windows-msvc]\nrustflags=['-C','target-feature=+crt-static']\n",
        )?;
        let mut scope = Project::load(temp.path())?.scope;
        assert!(scope.validate_inactive_targets().is_err());
        scope.rustc = Some("host: aarch64-apple-darwin".into());
        scope.validate_inactive_targets()?;
        scope.rustc = Some("host: x86_64-pc-windows-msvc".into());
        assert!(scope.validate_inactive_targets().is_err());
        for text in [
            "[target.'cfg(unix)']\nrustflags=[]",
            "[target.x86_64-pc-windows-msvc]\nrunner='custom'",
            "[target.x86_64-pc-windows-msvc]\nrustflags='-C opt-level=3'",
        ] {
            fs::write(&config, text)?;
            assert!(Project::load(temp.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn scripts_are_exact_manifest_targets_outside_production_discovery() -> Result<()> {
        let temp = fixture("")?;
        fs::write(temp.path().join("build.rs"), "fn main() {}")?;
        let project = Project::load(temp.path())?;
        assert_eq!(project.scope.build_scripts.len(), 1);
        assert_eq!(project.scope.entries(), vec![PathBuf::from("src/main.rs")]);
        fs::write(temp.path().join("src/main.rs"), "mod helper; fn main() {}")?;
        fs::write(
            temp.path().join("src/helper.rs"),
            "pub fn enabled() -> bool { true }",
        )?;
        let found = super::super::discovery::discover_packages(
            temp.path(),
            &project.scope.entries(),
            &[],
            &[PathBuf::from("src/helper.rs")],
            &crate::mutation::Scope::new(&[], &[])?,
            &crate::cancellation::Cancellation::default(),
        )?;
        assert!(found.mutations.is_empty());
        assert!(
            found
                .exclusions
                .iter()
                .any(|text| text.contains("project build script"))
        );
        let manifest = temp.path().join("Cargo.toml");
        let mut value: toml::Value = toml::from_str(&fs::read_to_string(&manifest)?)?;
        value["package"]
            .as_table_mut()
            .unwrap()
            .insert("build".into(), false.into());
        fs::write(&manifest, toml::to_string(&value)?)?;
        assert!(Project::load(temp.path())?.scope.build_scripts.is_empty());
        Ok(())
    }

    fn fixture(extra: &str) -> Result<tempfile::TempDir> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::create_dir(temp.path().join("src"))?;
        fs::write(temp.path().join("src/main.rs"), "fn main() {}")?;
        fs::write(
            temp.path().join("Cargo.lock"),
            "version = 4\n[[package]]\nname = 'sample'\nversion = '0.0.0'\n",
        )?;
        fs::write(
            temp.path().join("Cargo.toml"),
            format!("[package]\nname = 'sample'\nversion = '0.0.0'\nedition = '2024'\n{extra}"),
        )?;
        Ok(temp)
    }

    #[test]
    fn reruns_require_matching_execution_identity_but_allow_discovery_changes() -> Result<()> {
        let temp = fixture("")?;
        let mut scope = Project::load(temp.path())?.scope;
        scope.rustc = Some("rustc test-version with host".into());
        scope.cargo = Some("cargo test-version".into());
        let saved = serde_json::to_value(&scope)?;
        let mut current = scope.clone();
        current
            .discovery_exclusions
            .push("new test-only module".into());
        scope.validate_rerun(&current)?;
        for (field, value, expected) in [
            ("package", serde_json::json!("other"), "package"),
            (
                "manifest_fingerprint",
                serde_json::json!("changed"),
                "Cargo.toml",
            ),
            (
                "lockfile_fingerprint",
                serde_json::json!("changed"),
                "Cargo.lock",
            ),
            ("default_features", serde_json::json!(false), "features"),
            ("test_scope", serde_json::json!("library"), "test scope"),
            ("profile", serde_json::json!("release"), "profile"),
            ("rustc", serde_json::json!("other rustc"), "rustc toolchain"),
            ("cargo", serde_json::json!("other cargo"), "Cargo toolchain"),
        ] {
            let mut changed = saved.clone();
            changed[field] = value;
            let changed: ExecutionScope = serde_json::from_value(changed)?;
            let error = scope.validate_rerun(&changed).unwrap_err();
            assert!(error.to_string().contains(expected), "{field}: {error}");
        }
        for field in ["manifest_fingerprint", "rustc", "cargo"] {
            let mut legacy = saved.clone();
            legacy.as_object_mut().unwrap().remove(field);
            let legacy: ExecutionScope = serde_json::from_value(legacy)?;
            assert!(
                legacy
                    .validate_rerun_record()
                    .unwrap_err()
                    .to_string()
                    .contains("fresh scan")
            );
        }
        Ok(())
    }

    #[test]
    fn legacy_binary_reports_normalize_and_preserve_rerun_requirements() -> Result<()> {
        let temp = fixture("")?;
        let mut scope = Project::load(temp.path())?.scope;
        scope.rustc = Some("rustc test-version".into());
        scope.cargo = Some("cargo test-version".into());
        let mut legacy = serde_json::to_value(&scope)?;
        legacy.as_object_mut().unwrap().remove("targets");
        legacy["binary"] = "sample".into();
        legacy["source"] = "src/main.rs".into();
        legacy["edition"] = "2024".into();
        let restored: ExecutionScope = serde_json::from_value(legacy.clone())?;
        restored.validate_rerun(&scope)?;
        scope.validate_rerun(&restored)?;
        let rewritten = serde_json::to_value(restored)?;
        assert!(rewritten.get("binary").is_none());
        assert_eq!(rewritten["targets"], serde_json::to_value(&scope.targets)?);
        for field in ["manifest_fingerprint", "rustc", "cargo"] {
            let mut incomplete = legacy.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            let readable: ExecutionScope = serde_json::from_value(incomplete)?;
            assert!(readable.validate_rerun(&scope).is_err());
        }
        Ok(())
    }

    #[test]
    fn target_identity_changes_require_a_fresh_scan() -> Result<()> {
        let temp = fixture("")?;
        let mut scope = Project::load(temp.path())?.scope;
        scope.rustc = Some("rustc test-version".into());
        scope.cargo = Some("cargo test-version".into());
        let saved = serde_json::to_value(&scope)?;
        for (field, value) in [
            ("name", "renamed"),
            ("source", "src/other.rs"),
            ("edition", "2021"),
            ("kind", "lib"),
        ] {
            let mut changed = saved.clone();
            changed["targets"][0][field] = value.into();
            let changed: ExecutionScope = serde_json::from_value(changed)?;
            assert!(
                scope
                    .validate_rerun(&changed)
                    .unwrap_err()
                    .to_string()
                    .contains("production targets")
            );
        }
        let mut expanded = scope.clone();
        let mut library = scope.targets[0].clone();
        library.kind = TargetKind::Lib;
        library.source = "src/lib.rs".into();
        expanded.targets.push(library);
        // An added target and a removed target both invalidate a saved run.
        assert!(scope.validate_rerun(&expanded).is_err());
        assert!(expanded.validate_rerun(&scope).is_err());
        let roundtrip: ExecutionScope = serde_json::from_value(serde_json::to_value(&expanded)?)?;
        roundtrip.validate_rerun(&expanded)?;
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_malformed_saved_target_inventories() -> Result<()> {
        let temp = fixture("")?;
        let saved = serde_json::to_value(Project::load(temp.path())?.scope)?;
        for (field, value) in [
            ("name", ""),
            ("source", ""),
            ("source", "/tmp/main.rs"),
            ("source", "../main.rs"),
            ("edition", "future"),
            ("kind", "proc-macro"),
        ] {
            let mut changed = saved.clone();
            changed["targets"][0][field] = value.into();
            assert!(
                serde_json::from_value::<ExecutionScope>(changed).is_err(),
                "{field}: {value}"
            );
        }
        let mut duplicate = saved.clone();
        duplicate["targets"]
            .as_array_mut()
            .unwrap()
            .push(saved["targets"][0].clone());
        assert!(serde_json::from_value::<ExecutionScope>(duplicate).is_err());
        let mut empty = saved.clone();
        empty["targets"] = serde_json::json!([]);
        assert!(serde_json::from_value::<ExecutionScope>(empty).is_err());
        let mut ambiguous = saved.clone();
        ambiguous["binary"] = "other".into();
        assert!(serde_json::from_value::<ExecutionScope>(ambiguous).is_err());
        let mut reversed = saved.clone();
        let mut library = saved["targets"][0].clone();
        library["kind"] = "lib".into();
        reversed["targets"] = serde_json::json!([library, saved["targets"][0]]);
        assert!(serde_json::from_value::<ExecutionScope>(reversed).is_err());
        Ok(())
    }

    #[test]
    fn metadata_must_match_selected_target_identity_and_crate_type() -> Result<()> {
        let temp = fixture("[[bin]]\nname = 'custom'\npath = 'src/main.rs'\nedition = '2021'")?;
        let root = temp.path();
        let project = Project::load(root)?;
        assert_eq!(project.scope.targets[0].edition, "2021");
        let metadata = serde_json::json!({
            "workspace_members": ["package-id"], "workspace_root": root,
            "packages": [{"id": "package-id", "name": "sample",
                "manifest_path": root.join("Cargo.toml"),
                "targets": [{"kind": ["bin"], "crate_types": ["bin"], "test": true,
                    "name": "custom", "src_path": root.join("src/main.rs"), "edition": "2021"}]}]
        });
        project.validate_metadata(root, &metadata)?;
        for (field, value) in [
            ("name", serde_json::json!("other")),
            ("edition", serde_json::json!("2024")),
            ("src_path", serde_json::json!(root.join("Cargo.toml"))),
            ("crate_types", serde_json::json!(["rlib"])),
            ("kind", serde_json::json!(["lib"])),
            ("test", serde_json::json!(false)),
        ] {
            let mut changed = metadata.clone();
            changed["packages"][0]["targets"][0][field] = value;
            assert!(
                project.validate_metadata(root, &changed).is_err(),
                "{field}"
            );
        }
        for targets in [
            serde_json::json!([]),
            serde_json::json!([
                metadata["packages"][0]["targets"][0],
                metadata["packages"][0]["targets"][0]
            ]),
        ] {
            let mut changed = metadata.clone();
            changed["packages"][0]["targets"] = targets;
            assert!(project.validate_metadata(root, &changed).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_unsupported_layouts_before_building() -> Result<()> {
        for (extra, expected) in [
            ("build = 'generate.rs'", "build script"),
            ("[lib]\nproc-macro = true", "proc macros"),
            ("[workspace]\nmembers = ['sibling']", "matches no package"),
            (
                "[dependencies]\nother = { path = '../other' }",
                "dependencies",
            ),
            (
                "[target.'cfg(unix)'.dependencies]\nother = { path = 'other' }",
                "dependencies",
            ),
            ("[patch.crates-io]\nother = { path = 'other' }", "overrides"),
            ("[[test]]\nname = 'custom'\nharness = false", "harness"),
        ] {
            let temp = fixture(extra)?;
            let error = Project::load(temp.path())
                .err()
                .context("unsupported project was accepted")?;
            assert!(error.to_string().contains(expected), "{extra}: {error:#}");
        }
        let temp = fixture("")?;
        let project = Project::load(temp.path())?;
        assert_eq!(project.scope.package, "sample");
        assert_eq!(project.scope.targets[0].source, Path::new("src/main.rs"));
        assert!(project.excluded.contains(&temp.path().join("target")));
        Ok(())
    }

    #[test]
    fn accepts_git_dependencies_active_profiles_and_aliases_with_bound_identity() -> Result<()> {
        let plain = Project::load(fixture("")?.path())?.scope;
        for extra in [
            "[dependencies]\nother = { git = 'https://example.invalid/other', rev = 'abc' }",
            "[target.'cfg(unix)'.dev-dependencies]\nother = { git = 'https://example.invalid/o' }",
            "[profile.dev]\ndebug = 1\n[profile.dev.package.other]\ndebug-assertions = false",
        ] {
            let temp = fixture(extra)?;
            let scope = Project::load(temp.path())?.scope;
            assert_ne!(
                scope.manifest_fingerprint, plain.manifest_fingerprint,
                "{extra}"
            );
        }
        let temp = fixture("")?;
        fs::create_dir(temp.path().join(".cargo"))?;
        let config = temp.path().join(".cargo/config.toml");
        fs::write(&config, "[alias]\nxtask = 'run --package xtask --'")?;
        Project::load(temp.path())?;
        // Profiles in Cargo configuration stay outside the manifest fingerprint.
        fs::write(&config, "[profile.dev]\nopt-level = 1")?;
        assert!(Project::load(temp.path()).is_err());
        Ok(())
    }

    #[test]
    fn toolchain_files_must_apply_unchanged_inside_isolated_copies() -> Result<()> {
        let temp = fixture("")?;
        let root = temp.path();
        for (name, text, accepted) in [
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = '1.99.1'\ncomponents = ['clippy']",
                true,
            ),
            ("rust-toolchain", "[toolchain]\nchannel = 'stable'", true),
            ("rust-toolchain", "stable\n", true),
            ("rust-toolchain.toml", "stable", false),
            (
                "rust-toolchain.toml",
                "[toolchain]\npath = '../local'",
                false,
            ),
            ("rust-toolchain", "/opt/rust\n", false),
            ("rust-toolchain", "", false),
        ] {
            let path = root.join(name);
            fs::write(&path, text)?;
            assert_eq!(Project::load(root).is_ok(), accepted, "{name}: {text}");
            fs::remove_file(path)?;
        }
        // An enclosing override selects the original toolchain but not the copy's.
        let child = root.join("child");
        fs::create_dir_all(child.join("src"))?;
        fs::write(child.join("src/main.rs"), "fn main() {}")?;
        for name in ["Cargo.toml", "Cargo.lock"] {
            fs::copy(root.join(name), child.join(name))?;
        }
        Project::load(&child)?;
        fs::write(
            root.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = 'stable'",
        )?;
        let error = Project::load(&child)
            .err()
            .context("accepted outer override")?;
        assert!(error.to_string().contains("outside the project root"));
        Ok(())
    }

    #[test]
    fn library_targets_follow_names_paths_editions_and_auto_discovery() -> Result<()> {
        let temp = fixture("")?;
        let root = temp.path();
        fs::write(root.join("src/lib.rs"), "pub fn enabled() -> bool { true }")?;
        let combined = Project::load(root)?;
        assert_eq!(combined.scope.targets.len(), 2);
        assert_eq!(combined.scope.targets[1].kind, TargetKind::Lib);
        fs::remove_file(root.join("src/main.rs"))?;
        assert_eq!(Project::load(root)?.scope.targets.len(), 1);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'sample-package'\nversion = '0.0.0'\nedition = '2024'\nautobins = false\n[lib]\nname = 'api'\npath = 'src/lib.rs'\nedition = '2021'\ncrate-type = ['rlib']",
        )?;
        let library = Project::load(root)?;
        assert_eq!(library.scope.targets[0].name, "api");
        assert_eq!(library.scope.targets[0].edition, "2021");
        fs::write(root.join("src/main.rs"), "fn main() {}")?;
        assert_eq!(Project::load(root)?.scope.targets.len(), 1);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'sample-package'\nversion = '0.0.0'\nedition = '2024'\nautolib = false",
        )?;
        assert_eq!(Project::load(root)?.scope.targets[0].kind, TargetKind::Bin);
        fs::create_dir(root.join("src/bin"))?;
        fs::write(root.join("src/bin/extra.rs"), "fn main() {}")?;
        let several = Project::load(root)?.scope;
        assert_eq!(
            several.entries(),
            [
                PathBuf::from("src/bin/extra.rs"),
                PathBuf::from("src/main.rs")
            ]
        );
        let restored: ExecutionScope = serde_json::from_value(serde_json::to_value(&several)?)?;
        assert_eq!(restored, several);
        fs::remove_file(root.join("src/main.rs"))?;
        assert_eq!(Project::load(root)?.scope.targets[0].name, "extra");
        Ok(())
    }

    #[test]
    fn rejects_unsupported_library_settings_and_paths() -> Result<()> {
        for extra in [
            "proc-macro = true",
            "crate-type = ['cdylib']",
            "crate-type = ['lib', 'rlib']",
            "test = false",
            "harness = false",
            "required-features = ['optional']",
            "path = '../outside.rs'",
        ] {
            let temp = fixture(&format!("[lib]\n{extra}"))?;
            fs::write(temp.path().join("src/lib.rs"), "")?;
            assert!(Project::load(temp.path()).is_err(), "{extra}");
        }
        Ok(())
    }

    #[test]
    fn validates_workspace_membership_and_cargo_configuration() -> Result<()> {
        let parent = fixture("[workspace]\nmembers = ['child']")?;
        let child = parent.path().join("child");
        fs::create_dir_all(child.join("src"))?;
        fs::write(
            child.join("Cargo.toml"),
            "[package]\nname = 'child'\nversion = '0.0.0'",
        )?;
        fs::write(child.join("src/main.rs"), "fn main() {}")?;
        assert!(
            Project::load(&child)
                .err()
                .unwrap()
                .to_string()
                .contains("enclosing workspace")
        );
        let temp = fixture("")?;
        fs::create_dir(temp.path().join(".cargo"))?;
        fs::write(
            temp.path().join(".cargo/config.toml"),
            "[build]\nrustflags = ['--cfg', 'unexpected']",
        )?;
        assert!(
            Project::load(temp.path())
                .err()
                .unwrap()
                .to_string()
                .contains("build.rustflags")
        );
        fs::write(
            temp.path().join(".cargo/config.toml"),
            "[build]\ntarget-dir = 'src'",
        )?;
        assert!(
            Project::load(temp.path())
                .err()
                .unwrap()
                .to_string()
                .contains("overlaps source")
        );
        Ok(())
    }
}

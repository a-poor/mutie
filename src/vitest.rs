//! Runs a project's own Vitest, unmodified, and reads its normal JSON results.
//!
//! The original code must pass first. After that, any failed run means the mutation
//! was caught, whether a test, a hook, an import or an unhandled error failed it.
//! A run that doesn't finish or doesn't report its results is an error, not a catch.
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead, BufReader, Write},
    num::NonZeroUsize,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    cancellation::Cancellation,
    capture::Capture,
    command::{CommandOutput, OutcomeEvidence},
    mutation::Scope,
    process,
    report::Outcome,
};

mod script;

pub const ENTRY: &str = "node_modules/vitest/vitest.mjs";

/// Files at the project root that decide which tests run and how.
const SETTINGS: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "tsconfig.json",
];

/// What was run, saved so that a focused rerun uses the same tools and settings.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionScope {
    pub package: String,
    pub node: String,
    pub vitest: String,
    /// Arguments after `vitest run`.
    pub arguments: Vec<String>,
    /// Variables that the project's test script sets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    pub fingerprints: BTreeMap<String, String>,
}

impl ExecutionScope {
    pub fn command(&self) -> String {
        self.environment
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .chain(["vitest run".to_owned()])
            .chain(self.arguments.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn validate_record(&self) -> Result<()> {
        ensure!(
            !self.node.is_empty() && !self.vitest.is_empty(),
            "saved Vitest run has no Node or Vitest version"
        );
        ensure!(
            self.fingerprints.contains_key("package.json")
                && self.fingerprints.values().all(|value| {
                    value.strip_prefix("sha256:").is_some_and(|digest| {
                        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                }),
            "invalid saved Vitest fingerprint"
        );
        Ok(())
    }

    pub fn validate_rerun(&self, current: &Self) -> Result<()> {
        self.validate_record()?;
        let mut changed: Vec<String> = [
            ("the package", self.package != current.package),
            ("the Node version", self.node != current.node),
            ("the Vitest version", self.vitest != current.vitest),
            (
                "the test command",
                self.arguments != current.arguments || self.environment != current.environment,
            ),
        ]
        .into_iter()
        .filter(|(_, changed)| *changed)
        .map(|(name, _)| name.to_owned())
        .collect();
        changed.extend(
            self.fingerprints
                .keys()
                .chain(current.fingerprints.keys())
                .filter(|name| self.fingerprints.get(*name) != current.fingerprints.get(*name))
                .cloned(),
        );
        changed.sort();
        changed.dedup();
        ensure!(
            changed.is_empty(),
            "{} changed since the saved run; start a fresh scan; no mutations were run",
            changed.join(", ")
        );
        Ok(())
    }
}

pub async fn list(config: &crate::config::RunConfig, cancellation: &Cancellation) -> Result<()> {
    let found = discover(
        &config.module_root,
        &Scope::new(&config.include, &config.exclude)?,
        cancellation,
    )?;
    let mutations = config.select(found.mutations)?;
    if config.json {
        println!(
            "{}",
            serde_json::json!({"kind":"discovery", "language":"vitest",
            "mutations":mutations.iter().enumerate().map(|(i, m)| crate::mutation::preview_json(i + 1, m)).collect::<Vec<_>>(),
            "exclusions":found.exclusions})
        );
        return Ok(());
    }
    for exclusion in found.exclusions {
        println!("Excluded {exclusion}");
    }
    for (index, mutation) in mutations.iter().enumerate() {
        println!(
            "{}: {} {}",
            index + 1,
            mutation.operator,
            mutation.description()
        );
    }
    println!("{} mutations", mutations.len());
    Ok(())
}

pub use crate::javascript::discover_project as discover;

#[derive(Deserialize)]
struct Package {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    scripts: BTreeMap<String, serde_json::Value>,
}

fn package(path: &Path) -> Result<Package> {
    let source = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(source.trim_start_matches('\u{feff}'))
        .with_context(|| format!("parsing {}", path.display()))
}

pub async fn execution_scope(
    root: &Path,
    arguments: Option<&[String]>,
    cancellation: &Cancellation,
) -> Result<ExecutionScope> {
    let project = package(&root.join("package.json"))?;
    ensure!(
        root.join(ENTRY).is_file(),
        "Vitest isn't installed in this project's node_modules; install its dependencies, then try again"
    );
    let vitest = package(&root.join("node_modules/vitest/package.json"))?.version;
    ensure!(
        vitest
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= 1),
        "Vitest {vitest} is too old; Mutie needs Vitest 1.0 or later"
    );
    let command = match arguments {
        Some(arguments) => script::Command {
            arguments: arguments.to_vec(),
            ..Default::default()
        },
        None => project
            .scripts
            .get("test")
            .and_then(|script| script.as_str())
            .and_then(script::vitest)
            .unwrap_or_default(),
    };
    let mut fingerprints = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_file()
            && (SETTINGS.contains(&name.as_str())
                || name.starts_with("vitest.")
                || name.starts_with("vite.config."))
        {
            fingerprints.insert(name, fingerprint(&entry.path())?);
        }
    }
    for name in command.files() {
        let path = root.join(name);
        if path.is_file() {
            fingerprints.insert(name.to_owned(), fingerprint(&path)?);
        }
    }
    Ok(ExecutionScope {
        package: project.name,
        node: node_version(root, cancellation).await?,
        vitest,
        arguments: command.arguments,
        environment: command.environment,
        fingerprints,
    })
}

fn fingerprint(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

/// Package scripts find the project's installed tools on `PATH`, so tests may too.
fn search_path(root: &Path) -> Result<OsString> {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(
        [root.join("node_modules/.bin")]
            .into_iter()
            .chain(std::env::split_paths(&inherited)),
    )
    .context("adding node_modules/.bin to PATH")
}

async fn node_version(root: &Path, cancellation: &Cancellation) -> Result<String> {
    let output = process::run_with_env(
        "node",
        &["--version"],
        root,
        Duration::from_secs(10),
        NonZeroUsize::new(4096),
        cancellation,
        &[("PATH", &search_path(root)?)],
    )
    .await
    .context("running node --version; Vitest needs Node on PATH")?;
    cancellation.check()?;
    ensure!(
        output.status.success() && !output.timed_out && output.capture_error.is_none(),
        "node --version failed: {}",
        output.stderr.text()?
    );
    Ok(output
        .stdout
        .text()?
        .trim()
        .trim_start_matches('v')
        .to_owned())
}

pub async fn test(
    root: &Path,
    limit: Duration,
    log_limit: Option<NonZeroUsize>,
    capture_limit: Option<NonZeroUsize>,
    scope: &ExecutionScope,
    cancellation: &Cancellation,
) -> Result<CommandOutput> {
    // Outside the project, so tests that inspect their own directory don't see it.
    let results = tempfile::Builder::new()
        .prefix("mutie-vitest-")
        .tempdir()
        .context("creating a directory for Vitest results")?;
    let file = results.path().join("results.json");
    // Broken code can leave temporary files behind, and tools cache there. Remove both.
    let scratch = results.path().join("tmp");
    std::fs::create_dir(&scratch).context("creating a temporary directory for the tests")?;
    let output = format!(
        "--outputFile={}",
        file.to_str()
            .context("temporary directory path is not UTF-8")?
    );
    let mut arguments = vec![ENTRY, "run"];
    arguments.extend(scope.arguments.iter().map(String::as_str));
    arguments.extend([
        // The first failure already answers the question.
        "--bail=1",
        // Coverage thresholds could fail a run whose tests all passed.
        "--coverage.enabled=false",
        // Besides being readable, the default reporter makes older versions exit with
        // a failure after an unhandled error. The JSON reporter alone doesn't.
        "--reporter=default",
        "--reporter=json",
        &output,
    ]);
    // Never wait for changes or write missing snapshots.
    let path = search_path(root)?;
    let mut environment = vec![
        ("CI", OsStr::new("true")),
        ("PATH", &path),
        ("TMPDIR", scratch.as_os_str()),
    ];
    environment.extend(
        scope
            .environment
            .iter()
            .map(|(name, value)| (name.as_str(), OsStr::new(value))),
    );
    let raw = process::run_with_env(
        "node",
        &arguments,
        root,
        limit,
        capture_limit,
        cancellation,
        &environment,
    )
    .await?;
    tokio::task::spawn_blocking(move || prepare(raw, &file, log_limit))
        .await
        .context("reading Vitest results panicked")?
}

fn prepare(
    mut raw: process::CommandOutput,
    results: &Path,
    log_limit: Option<NonZeroUsize>,
) -> Result<CommandOutput> {
    let mut rendered = tempfile::NamedTempFile::new()?;
    write_plain(&mut raw.stdout.reader()?, &mut rendered)?;
    write_plain(&mut raw.stderr.reader()?, &mut rendered)?;
    if let Some(error) = &raw.capture_error {
        writeln!(rendered, "\n[Output capture error: {error}]")?;
    }
    let mut text = Capture::utf8(rendered)?;
    let evidence = match classify(raw.status.code(), read_results(results)) {
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(format!("{error:#}\n{}", last_lines(&text.text()?, 30))),
    };
    raw.stdout.set_limit(log_limit);
    raw.stderr.set_limit(log_limit);
    text.set_limit(log_limit);
    Ok(CommandOutput {
        raw,
        text,
        evidence: OutcomeEvidence::Validated(evidence),
        tool: "Vitest",
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Results {
    success: bool,
    num_passed_tests: u64,
    num_failed_tests: u64,
    test_results: Vec<FileResult>,
}

#[derive(Debug, Deserialize)]
struct FileResult {
    status: String,
    #[serde(default)]
    message: Option<String>,
}

fn read_results(path: &Path) -> Option<Results> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn classify(code: Option<i32>, results: Option<Results>) -> Result<Outcome> {
    let Some(code) = code else {
        bail!("Vitest was stopped by a signal");
    };
    let Some(results) = results else {
        bail!("Vitest exited with code {code} without reporting its results");
    };
    ensure!(
        !results.test_results.is_empty(),
        "Vitest found no test files"
    );
    if code == 0 {
        ensure!(
            results.success && results.num_failed_tests == 0,
            "Vitest exited with code 0 but reported a failure"
        );
        ensure!(results.num_passed_tests > 0, "Vitest ran no tests");
        return Ok(Outcome::Missed);
    }
    let invalid_code = |file: &FileResult| {
        file.status == "failed"
            && file
                .message
                .as_ref()
                .is_some_and(|message| message.trim_start().starts_with("Transform failed"))
    };
    if results.num_failed_tests == 0 && results.test_results.iter().any(invalid_code) {
        return Ok(Outcome::BuildFailed);
    }
    Ok(Outcome::Killed)
}

/// Copy output without terminal colors. Vitest adds them whenever `CI` is set.
fn write_plain(reader: &mut impl std::io::Read, writer: &mut impl Write) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        let text = String::from_utf8_lossy(&line);
        let mut characters = text.chars().peekable();
        let mut plain = String::with_capacity(text.len());
        while let Some(character) = characters.next() {
            if character == '\u{1b}' && characters.peek() == Some(&'[') {
                characters.next();
                for character in characters.by_ref() {
                    if matches!(character, '@'..='~') {
                        break;
                    }
                }
            } else {
                plain.push(character);
            }
        }
        writer.write_all(plain.as_bytes())?;
        line.clear();
    }
    Ok(())
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<_> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

#[cfg(test)]
pub(crate) fn fixture_scope() -> ExecutionScope {
    ExecutionScope {
        package: "fixture".into(),
        node: "24.22.0".into(),
        vitest: "4.1.9".into(),
        arguments: vec![],
        environment: BTreeMap::new(),
        fingerprints: BTreeMap::from([(
            "package.json".into(),
            format!("sha256:{}", "a".repeat(64)),
        )]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(success: bool, passed: u64, failed: u64, files: &[(&str, &str)]) -> Option<Results> {
        // Shaped like Vitest's own file, including fields Mutie doesn't read.
        let value = serde_json::json!({
            "numTotalTests": passed + failed, "numPassedTests": passed, "numFailedTests": failed,
            "numPendingTests": 0, "startTime": 1, "success": success, "snapshot": {},
            "testResults": files.iter().map(|(status, message)| serde_json::json!({
                "assertionResults": [], "status": status, "message": message, "name": "/a.test.ts"
            })).collect::<Vec<_>>()
        });
        Some(serde_json::from_value(value).unwrap())
    }

    #[test]
    fn any_failed_run_is_a_catch_and_only_a_passing_run_is_a_miss() {
        let passed = ("passed", "");
        let failed = ("failed", "");
        for (code, results, expected) in [
            (0, results(true, 3, 0, &[passed]), Outcome::Missed),
            (1, results(false, 2, 1, &[passed, failed]), Outcome::Killed),
            // A module that throws while loading fails its file without running a test.
            (
                1,
                results(false, 0, 0, &[("failed", "boom")]),
                Outcome::Killed,
            ),
            // Every test passed, but Vitest failed the run for an unhandled error.
            (1, results(true, 3, 0, &[passed]), Outcome::Killed),
            (
                1,
                results(
                    false,
                    0,
                    0,
                    &[("failed", "Transform failed with 1 error:\n")],
                ),
                Outcome::BuildFailed,
            ),
            // A test that fails on its own message is still a failed test.
            (
                1,
                results(
                    false,
                    0,
                    1,
                    &[("failed", "Transform failed with 1 error:\n")],
                ),
                Outcome::Killed,
            ),
        ] {
            assert_eq!(classify(Some(code), results).unwrap(), expected);
        }
    }

    #[test]
    fn unfinished_runs_are_errors_whatever_their_exit_code() {
        let passed = ("passed", "");
        for (code, results, expected) in [
            (None, results(false, 0, 1, &[passed]), "stopped by a signal"),
            (Some(1), None, "without reporting its results"),
            (Some(0), None, "without reporting its results"),
            (Some(1), results(false, 0, 0, &[]), "no test files"),
            (Some(0), results(true, 0, 0, &[passed]), "ran no tests"),
            (
                Some(0),
                results(false, 1, 0, &[passed]),
                "reported a failure",
            ),
        ] {
            let error = classify(code, results).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("results.json");
        assert!(read_results(&path).is_none());
        fs::write(&path, r#"{"success":true,"numPassedTe"#).unwrap();
        assert!(read_results(&path).is_none());
    }

    #[test]
    fn saved_text_keeps_content_and_drops_colors() {
        let mut plain = Vec::new();
        write_plain(
            &mut "\u{1b}[31mFAIL\u{1b}[39m é [1m]\r\nlast\u{1b}[1;32".as_bytes(),
            &mut plain,
        )
        .unwrap();
        assert_eq!(String::from_utf8(plain).unwrap(), "FAIL é [1m]\r\nlast");
    }

    #[test]
    fn reruns_name_what_changed() {
        let saved = fixture_scope();
        saved.validate_rerun(&saved).unwrap();
        let change = |edit: fn(&mut ExecutionScope)| {
            let mut current = fixture_scope();
            edit(&mut current);
            saved.validate_rerun(&current).unwrap_err().to_string()
        };
        for (error, expected) in [
            (change(|s| s.package = "other".into()), "the package"),
            (change(|s| s.node = "26.0.0".into()), "the Node version"),
            (change(|s| s.vitest = "5.0.0".into()), "the Vitest version"),
            (
                change(|s| s.arguments.push("unit".into())),
                "the test command",
            ),
            (
                change(|s| {
                    s.fingerprints.insert(
                        "vitest.config.ts".into(),
                        format!("sha256:{}", "b".repeat(64)),
                    );
                }),
                "vitest.config.ts",
            ),
        ] {
            assert!(error.starts_with(expected), "{error}");
        }
        let mut corrupt = fixture_scope();
        corrupt
            .fingerprints
            .insert("package.json".into(), "sha256:no".into());
        assert!(corrupt.validate_record().is_err());
    }
}

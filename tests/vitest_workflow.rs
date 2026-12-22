//! Real pinned Vitest installations are opt-in; never recurse in self-mutation tests.
#![cfg(unix)]
#[path = "support/invocation.rs"]
mod invocation;
#[allow(unused_imports)]
use invocation::{Child, Command};

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

#[path = "support/vitest_dismissals.rs"]
mod review;

fn lockfile(root: &Path) -> &'static str {
    let locks: Vec<_> = [
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "bun.lock",
    ]
    .into_iter()
    .filter(|name| root.join(name).is_file())
    .collect();
    assert_eq!(
        locks.len(),
        1,
        "fixture must have exactly one manager lockfile"
    );
    locks[0]
}

/// Copy the prepared fixture, which has real Vitest packages installed.
fn project(directory: &Path, name: &str) -> PathBuf {
    let prepared = std::env::var_os("MUTIE_VITEST_FIXTURE").expect("set MUTIE_VITEST_FIXTURE");
    let root = directory.join(name);
    assert!(
        Command::new("cp")
            .arg("-R")
            .arg(prepared)
            .arg(&root)
            .status()
            .unwrap()
            .success()
    );
    root
}

fn run(root: &Path, reports: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mutie"));
    // Saved IDs and score expectations in these workflows use the Boolean fixture.
    command.arg(root).args([
        "--lang",
        "vitest",
        "--operator",
        "boolean_flip",
        "--ui",
        "plain",
        "--timeout",
        "20",
        "--baseline-timeout",
        "30",
    ]);
    if !args.contains(&"--list") {
        command.arg("--output-dir").arg(reports);
    }
    command.args(args).output().unwrap()
}
fn report(output: &Output) -> (PathBuf, Value, Value, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = PathBuf::from(
        stdout
            .lines()
            .find_map(|s| s.strip_prefix("Saving report to "))
            .unwrap_or_else(|| panic!("{output:?}")),
    );
    let read = |name| serde_json::from_slice(&fs::read(path.join(name)).unwrap()).unwrap();
    (
        path.clone(),
        read("run.json"),
        read("mutants.json"),
        read("outcomes.json"),
    )
}
#[test]
#[ignore = "requires MUTIE_VITEST_FIXTURE with installed dependencies"]
fn scored_runs_saved_evidence_stronger_tests_and_zero_exit_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(temp.path(), "project with spaces");
    let reports = temp.path().join("reports");
    let before: Vec<_> = [
        "src/flags.js",
        "src/flags.ts",
        lockfile(&root),
        "package.json",
    ]
    .into_iter()
    .map(|p| (p, fs::read(root.join(p)).unwrap()))
    .collect();
    let output = run(&root, &reports, &["--max-log-bytes", "32"]);
    assert!(output.status.success(), "{output:?}");
    let (directory, saved, inventory, outcomes) = report(&output);
    assert_eq!(saved["status"], "completed");
    assert_eq!(saved["score"]["killed"], 4);
    assert_eq!(saved["score"]["missed"], 2);
    assert!((saved["score"]["percentage"].as_f64().unwrap() - 200.0 / 3.0).abs() < 0.01);
    assert_eq!(saved["effective_config"]["lang"], "vitest");
    let node = Command::new("node").arg("--version").output().unwrap();
    assert_eq!(
        format!("v{}", saved["vitest_scope"]["node"].as_str().unwrap()),
        String::from_utf8_lossy(&node.stdout).trim()
    );
    let runner: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("node_modules/vitest/package.json")).unwrap())
            .unwrap();
    assert_eq!(saved["vitest_scope"]["vitest"], runner["version"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Running tests with vitest run"));
    assert_eq!(inventory["mutations"].as_array().unwrap().len(), 6);
    assert_eq!(outcomes["summary"]["killed"], 4);
    assert_eq!(outcomes["summary"]["missed"], 2);
    assert_eq!(outcomes["summary"]["errors"], 0);
    assert_eq!(outcomes["baseline"]["outcome"], "passed");
    for mutation in outcomes["mutations"].as_array().unwrap() {
        assert!(
            directory
                .join(mutation["logs"]["text"].as_str().unwrap())
                .is_file()
        );
        assert!(
            mutation["logs"]["stdout"]
                .as_str()
                .unwrap()
                .ends_with(".log")
        );
    }
    for (path, bytes) in &before {
        assert_eq!(fs::read(root.join(path)).unwrap(), *bytes);
    }
    assert!(!root.join(".mutie").exists());
    let browse = || {
        Command::new(env!("CARGO_BIN_EXE_mutie"))
            .arg("report")
            .arg(&directory)
            .output()
            .unwrap()
    };
    // Loading happens before terminal setup: this proves real reports pass the
    // shared reader without requiring a terminal or reopening the input project.
    let browser = browse();
    assert!(
        String::from_utf8_lossy(&browser.stderr).contains("requires interactive terminal"),
        "{browser:?}"
    );
    let run_bytes = fs::read(directory.join("run.json")).unwrap();
    let mut corrupted = saved.clone();
    corrupted["vitest_scope"]["fingerprints"]["package.json"] = "bad".into();
    fs::write(
        directory.join("run.json"),
        serde_json::to_vec(&corrupted).unwrap(),
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&browse().stderr).contains("invalid saved Vitest fingerprint"));
    fs::write(directory.join("run.json"), &run_bytes).unwrap();
    let original_report = fs::read(directory.join("outcomes.json")).unwrap();
    let test = root.join("test/flags.js.test.js");
    let original = fs::read_to_string(&test).unwrap();
    fs::write(
        &test,
        format!("{original}\ntest('stronger',()=>expect(fallback(false)).toBe(false));"),
    )
    .unwrap();
    let output = run(&root, &reports, &["--include", "src/flags.js"]);
    assert!(output.status.success(), "{output:?}");
    let (_, _, _, strengthened) = report(&output);
    assert_eq!(strengthened["summary"]["killed"], 3);
    assert_eq!(strengthened["summary"]["missed"], 0);
    assert_eq!(
        fs::read(directory.join("outcomes.json")).unwrap(),
        original_report
    );
    let rerun_args = ["--rerun-missed", directory.to_str().unwrap()];
    let output = run(&root, &reports, &rerun_args);
    assert!(output.status.success(), "{output:?}");
    let (_, rerun, selected, results) = report(&output);
    assert_eq!(selected["mutations"].as_array().unwrap().len(), 2);
    assert_eq!(results["summary"]["killed"], 1);
    assert_eq!(results["summary"]["missed"], 1);
    assert_eq!(rerun["score"]["scope"], "rerun");
    assert_eq!(
        rerun["rerun"]["mutations"],
        serde_json::json!([{"id":1,"source_id":3},{"id":2,"source_id":6}])
    );
    let ts_test = root.join("test/flags.ts.test.ts");
    let ts_original = fs::read_to_string(&ts_test).unwrap();
    fs::write(
        &ts_test,
        format!("{ts_original}\ntest('stronger',()=>expect(fallback(false)).toBe(false));"),
    )
    .unwrap();
    let output = run(
        &root,
        &reports,
        &["--rerun-missed", directory.to_str().unwrap(), "--id", "6"],
    );
    assert!(output.status.success(), "{output:?}");
    let (_, rerun, selected, results) = report(&output);
    assert_eq!(selected["mutations"].as_array().unwrap().len(), 1);
    assert_eq!(results["summary"]["killed"], 1);
    assert_eq!(results["summary"]["missed"], 0);
    assert_eq!(rerun["rerun"]["mutations"][0]["source_id"], 6);
    assert_eq!(
        fs::read(directory.join("outcomes.json")).unwrap(),
        original_report
    );
    assert_eq!(fs::read(directory.join("run.json")).unwrap(), run_bytes);
    for file in ["package.json", lockfile(&root), "tsconfig.json"] {
        let path = root.join(file);
        let original = fs::read(&path).ok();
        let modified = match &original {
            Some(bytes) => {
                let mut bytes = bytes.clone();
                bytes.push(b'\n');
                bytes
            }
            None => b"{}".to_vec(),
        };
        fs::write(&path, modified).unwrap();
        let output = run(&root, &reports, &rerun_args);
        assert!(!output.status.success(), "{file}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("{file} changed since the saved run")),
            "{file}: {output:?}"
        );
        let (_, failed, _, results) = report(&output);
        assert_eq!(failed["status"], "failed");
        assert!(results["baseline"].is_null());
        match original {
            Some(bytes) => fs::write(&path, bytes).unwrap(),
            None => fs::remove_file(&path).unwrap(),
        }
    }
    // Source edits invalidate saved IDs even if a boolean remains at the same location.
    let source = root.join("src/flags.js");
    let original = fs::read_to_string(&source).unwrap();
    fs::write(&source, format!("{original}\n// edited source\n")).unwrap();
    let output = run(
        &root,
        &reports,
        &[
            "--list",
            "--rerun",
            directory.to_str().unwrap(),
            "--id",
            "3",
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("source fingerprint changed"),
        "{output:?}"
    );
    fs::write(source, original).unwrap();
    let output = run(
        &root,
        &reports,
        &[
            "--list",
            "--rerun-missed",
            directory.to_str().unwrap(),
            "--id",
            "1",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Found 0 mutations"));
    // Successful process exit without a completed runner is an infrastructure failure.
    fs::write(
        root.join("node_modules/vitest/vitest.mjs"),
        "console.log('early exit diagnostic'); process.exit(0);",
    )
    .unwrap();
    let output = run(&root, &reports, &[]);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Baseline passed"));
    let (directory, saved, inventory, outcomes) = report(&output);
    assert_eq!(saved["status"], "failed");
    assert_eq!(outcomes["baseline"]["outcome"], "failed");
    assert!(inventory["mutations"].as_array().unwrap().is_empty());
    let log = directory.join(outcomes["baseline"]["logs"]["text"].as_str().unwrap());
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("early exit diagnostic")
    );
}

#[test]
fn unsupported_vitest_options_fail_before_execution() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("package.json"), "{}").unwrap();
    for (args, message) in [
        (vec!["--test-scope", "affected"], "only full test scope"),
        (
            vec!["--rust-build-cache", "worker"],
            "unknown field `build_cache`",
        ),
    ] {
        let output = run(root.path(), &root.path().join("reports"), &args);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
        assert!(!root.path().join("reports").exists());
    }
    for action in ["list", "check"] {
        let output = Command::new(env!("CARGO_BIN_EXE_mutie"))
            .args(["dismiss", "--lang", "vitest", "--module"])
            .arg(root.path())
            .arg(action)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn listing_needs_no_tools_and_missing_packages_are_explained() {
    let root = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let path = root.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("package.json", r#"{"scripts":{"test":"vitest"}}"#);
    write("vitest.config.ts", "throw new Error('must not run');");
    write("src/a.tsx", "export const A = () => <p hidden={true} />;");
    write("src/b.ts", "export const = ;");
    let mutie = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_mutie"))
            .current_dir(root.path())
            .env("PATH", "")
            .args(args)
            .output()
            .unwrap()
    };
    let output = mutie(&["list"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("src/a.tsx") && text.contains("1 mutations"),
        "{text}"
    );
    assert!(text.contains("Excluded src/b.ts: unsupported"), "{text}");
    let output = mutie(&["list", "--json"]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["mutations"].as_array().unwrap().len(), 1);
    let output = mutie(&["check"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Vitest isn't installed"),
        "{output:?}"
    );
    write("node_modules/vitest/vitest.mjs", "");
    write(
        "node_modules/vitest/package.json",
        r#"{"version":"0.34.6"}"#,
    );
    let output = mutie(&["check"]);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Vitest 0.34.6 is too old"),
        "{output:?}"
    );
}

#[test]
#[ignore = "requires MUTIE_VITEST_FIXTURE with installed dependencies"]
fn failures_anywhere_in_the_run_catch_the_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(temp.path(), "lifecycle project");
    let reports = temp.path().join("reports");
    let source = "export const ready = true;\n";
    fs::write(root.join("src/lifecycle.js"), source).unwrap();
    for (caught, code) in [
        (true, "test('body', () => expect(ready).toBe(true));"),
        (
            true,
            "beforeAll(() => expect(ready).toBe(true)); test('setup', () => {});",
        ),
        (
            true,
            "afterAll(() => expect(ready).toBe(true)); test('cleanup', () => {});",
        ),
        (
            true,
            "const extended = test.extend({value: async ({}, use) => { await use(1); expect(ready).toBe(true); }}); extended('fixture', ({value}) => expect(value).toBe(1));",
        ),
        (
            true,
            "if (!ready) throw new Error('while loading'); test('load', () => {});",
        ),
        (
            true,
            "test('late', async () => { if (!ready) Promise.reject(new Error('unhandled')); await new Promise(r => setTimeout(r, 50)); });",
        ),
        (
            true,
            "test('exit', () => { if (!ready) process.exit(0); });",
        ),
        (
            false,
            "test('unrelated', () => expect(typeof ready).toBe('boolean'));",
        ),
    ] {
        fs::write(
            root.join("test/lifecycle.test.js"),
            format!("import {{test,expect,beforeAll,afterAll}} from 'vitest';\nimport {{ready}} from '../src/lifecycle.js';\n{code}\n"),
        )
        .unwrap();
        let output = run(&root, &reports, &["--include", "src/lifecycle.js"]);
        assert!(output.status.success(), "{code}: {output:?}");
        let (_, saved, inventory, outcomes) = report(&output);
        assert_eq!(inventory["mutations"].as_array().unwrap().len(), 1);
        assert_eq!(outcomes["baseline"]["outcome"], "passed", "{code}");
        assert_eq!(
            outcomes["mutations"][0]["outcome"],
            if caught { "killed" } else { "missed" },
            "{code}"
        );
        assert_eq!(saved["score"]["killed"], u64::from(caught));
        assert_eq!(
            fs::read_to_string(root.join("src/lifecycle.js")).unwrap(),
            source
        );
    }
}

#[test]
#[ignore = "requires MUTIE_VITEST_FIXTURE with installed dependencies"]
fn projects_keep_their_own_configuration_script_and_syntax() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(temp.path(), "config project");
    for directory in ["src", "test"] {
        fs::remove_dir_all(root.join(directory)).unwrap();
    }
    let write = |name: &str, text: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(root.join("package.json")).unwrap()).unwrap();
    manifest["scripts"]["test"] =
        "tsc --noEmit && KIND=unit vitest run unit --config config/vitest.config.mjs --coverage"
            .into();
    write("package.json", &manifest.to_string());
    // Globals, an alias, a setup file, other reporters and impossible coverage.
    write(
        "config/vitest.config.mjs",
        "import { writeFileSync } from 'node:fs'; writeFileSync('config-ran', ''); export default { test: { globals: true, include: ['checks/**/*.ts'], setupFiles: ['./checks/setup.ts'], reporters: ['verbose'], outputFile: 'theirs.txt', coverage: { enabled: true, thresholds: { lines: 100 } } }, resolve: { alias: { '@': new URL('../src', import.meta.url).pathname } } };",
    );
    write(
        "checks/setup.ts",
        "import { writeFileSync } from 'node:fs'; import { tmpdir } from 'node:os'; writeFileSync(tmpdir() + '/mutie-left-behind', ''); (globalThis as any).kind = process.env.KIND;",
    );
    write(
        "checks/unit.ts",
        "import { execFileSync } from 'node:child_process'; import { View } from '@/view'; test('view', () => { expect(execFileSync('installed-tool').toString()).toBe('found'); expect(kind).toBe('unit'); expect(View({ open: true })).toMatchObject(['p', { hidden: false }, 'text']); });",
    );
    let tool = root.join("node_modules/.bin/installed-tool");
    fs::write(&tool, "#!/bin/sh\nprintf found\n").unwrap();
    fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    write(
        "checks/broken.ts",
        "test('not part of the test script', () => { throw new Error('no'); });",
    );
    write(
        "src/view.tsx",
        "/** @jsxRuntime classic */\n/** @jsx h */\nconst h = (...parts: unknown[]) => parts;\nexport const View = (p: { open: boolean }) => p.open ? <p hidden={false}>text</p> : true;\n",
    );
    let reports = temp.path().join("reports");
    let output = run(&root, &reports, &[]);
    assert!(output.status.success(), "{output:?}");
    let (directory, saved, _, outcomes) = report(&output);
    assert_eq!(outcomes["summary"]["killed"], 1, "{outcomes}");
    assert_eq!(outcomes["summary"]["missed"], 1, "{outcomes}");
    assert_eq!(
        saved["vitest_scope"]["arguments"],
        serde_json::json!(["unit", "--config", "config/vitest.config.mjs"])
    );
    assert_eq!(saved["vitest_scope"]["environment"]["KIND"], "unit");
    // Whatever the tests leave in the temporary directory is removed with the run.
    assert!(!std::env::temp_dir().join("mutie-left-behind").exists());
    for name in ["config-ran", "coverage", "theirs.txt"] {
        assert!(!root.join(name).exists(), "{name}");
    }
    // Configuration reached through the test script counts as a change too.
    let config = fs::read_to_string(root.join("config/vitest.config.mjs")).unwrap();
    write("config/vitest.config.mjs", &format!("{config}\n"));
    let output = run(&root, &reports, &["--rerun", directory.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("config/vitest.config.mjs changed since the saved run"),
        "{output:?}"
    );
}

#[test]
#[ignore = "requires MUTIE_VITEST_FIXTURE with installed dependencies"]
fn parallel_workers_agree_with_one_worker_and_hangs_time_out() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(temp.path(), "parallel project");
    let reports = temp.path().join("reports");
    let outcomes = |args: &[&str]| {
        let output = run(&root, &reports, args);
        assert!(output.status.success(), "{output:?}");
        let (_, _, _, outcomes) = report(&output);
        let mut outcomes: Vec<_> = outcomes["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["id"].as_u64(), m["outcome"].as_str().unwrap().to_owned()))
            .collect();
        outcomes.sort();
        outcomes
    };
    let one = outcomes(&[]);
    assert_eq!(one.len(), 6);
    assert_eq!(outcomes(&["--jobs", "3"]), one);
    fs::write(
        root.join("src/hang.js"),
        "export const stop = true;\nexport const wait = () => { while (!stop); return 1; };\n",
    )
    .unwrap();
    fs::write(
        root.join("test/hang.test.js"),
        "import {test,expect} from 'vitest'; import {wait} from '../src/hang.js'; test('hang', () => expect(wait()).toBe(1));",
    )
    .unwrap();
    let hung = outcomes(&["--include", "src/hang.js"]);
    assert_eq!(hung, [(Some(1), "timeout".to_owned())]);
}

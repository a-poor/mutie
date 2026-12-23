#![cfg(unix)]
//! A run with a time limit checks what fits, spread across files, and reports the rest
//! as not checked without failing; `rerun --unchecked` picks them up.

#[path = "support/shell_fixture.rs"]
mod shell_fixture;

use serde_json::Value;
use std::{fs, path::Path, process::Command};

/// Every mutated test run takes three seconds; the original passes at once.
const GO: &str = r#"#!/bin/sh
if [ "$1" = list ]; then
    printf '{"Dir":"%s","ImportPath":"example.com/limit","Name":"p","GoFiles":["a.go","b.go"]}\n' "$PWD"
    exit 0
fi
if grep -q false a.go b.go; then
    sleep 3
    printf '{"Action":"fail","Package":"example.com/limit"}\n'
    exit 1
fi
printf '{"Action":"pass","Package":"example.com/limit"}\n'
"#;

fn mutie(temp: &Path, args: &[&str]) -> (i32, Vec<Value>) {
    let mut path = vec![temp.join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let output = Command::new(env!("CARGO_BIN_EXE_mutie"))
        .arg("--path")
        .arg(temp.join("module"))
        .args(args)
        .env("PATH", std::env::join_paths(path).unwrap())
        .output()
        .unwrap();
    let events = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output.status.code().unwrap(), events)
}

fn finished(events: &[Value]) -> Vec<(u64, String)> {
    let mut found: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "mutation_finished")
        .map(|event| {
            let answer = event["outcome"].as_str().or(event["state"].as_str());
            (event["id"].as_u64().unwrap(), answer.unwrap().to_owned())
        })
        .collect();
    found.sort();
    found
}

#[test]
fn time_limit_checks_what_fits_and_leaves_the_rest_for_a_rerun() {
    let temp = tempfile::tempdir().unwrap();
    let (root, bin) = (temp.path().join("module"), temp.path().join("bin"));
    fs::create_dir(&root).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(root.join("go.mod"), "module example.com/limit\n").unwrap();
    fs::write(
        root.join("a.go"),
        "package p\n\nvar a = true\nvar b = true\n",
    )
    .unwrap();
    fs::write(root.join("b.go"), "package p\n\nvar c = true\n").unwrap();
    shell_fixture::install(&root, &bin.join("go"), GO);

    // The first check ends after about 3 s and the second after 6; a third would end
    // after 9, past the limit. Checks alternate between files, so b.go comes second.
    let (code, events) = mutie(
        temp.path(),
        &["run", "--json", "--timeout", "30", "--time-limit", "8s"],
    );
    let plan = events.iter().find(|e| e["event"] == "plan").unwrap();
    assert_eq!(plan["total"], 3, "{events:#?}");
    assert_eq!(
        finished(&events),
        [
            (1, "killed".to_owned()),
            (2, "not_checked".to_owned()),
            (3, "killed".to_owned())
        ],
        "{events:#?}"
    );
    let summary = events.last().unwrap();
    assert_eq!(summary["status"], "completed", "{summary:#}");
    assert_eq!(summary["outcomes"]["not_checked"], 1);
    assert_eq!(
        (&summary["completed"], &summary["not_checked"]),
        (&2.into(), &1.into())
    );
    assert_eq!(summary["score"]["not_checked"], 1);
    assert_eq!(summary["score"]["percentage"], 100.0);
    assert_eq!(code, 0, "{summary:#}");
    let report = Path::new(summary["report"].as_str().unwrap()).to_owned();
    let run: Value = serde_json::from_slice(&fs::read(report.join("run.json")).unwrap()).unwrap();
    assert_eq!(run["effective_config"]["time_limit"], 8);
    let text = fs::read_to_string(report.join("summary.txt")).unwrap();
    assert!(text.contains("Not checked: 1 (time limit"), "{text}");

    let (code, events) = mutie(
        temp.path(),
        &["rerun", report.to_str().unwrap(), "--unchecked", "--json"],
    );
    assert_eq!(code, 0, "{events:#?}");
    assert_eq!(finished(&events), [(1, "killed".to_owned())], "{events:#?}");
    let mutation = events.iter().find(|e| e["event"] == "mutation").unwrap();
    assert_eq!(mutation["source_id"], 2);
    assert_eq!(
        fs::read_to_string(root.join("a.go")).unwrap(),
        "package p\n\nvar a = true\nvar b = true\n"
    );
}

#[test]
fn invalid_time_limits_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let (code, _) = mutie(temp.path(), &["run", "--time-limit", "10x"]);
    assert_eq!(code, 2);
    let output = Command::new(env!("CARGO_BIN_EXE_mutie"))
        .args(["run", "--time-limit", "0m"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("invalid time limit"),
        "{output:?}"
    );
}

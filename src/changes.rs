//! Line selection for `--since`: source lines that differ from a Git revision, and the
//! lines on either side of removed code.
//! Git only narrows mutation locations. Baselines and test suites stay complete.
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::{cli::Lang, mutation::Mutation, node::fingerprint};

#[derive(Clone, Debug, Serialize)]
pub struct Changes {
    pub revision: String,
    /// Where `HEAD` diverged from `revision`; the working tree is compared with it.
    pub base: String,
    #[serde(skip)]
    extensions: &'static [&'static str],
    #[serde(skip)]
    files: BTreeMap<PathBuf, ChangedFile>,
}

/// First and last one-based line, inclusive.
type Lines = (usize, usize);

#[derive(Clone, Debug)]
struct ChangedFile {
    lines: Vec<Lines>,
    fingerprint: String,
}

fn extensions(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::Go | Lang::Auto => &["go"],
        Lang::Rust => &["rs"],
        Lang::Python => &["py"],
        Lang::Vitest | Lang::Node | Lang::Bun => {
            &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"]
        }
    }
}

impl Changes {
    /// Read-only: never refreshes the project's index or starts external diff tools.
    pub fn load(root: &Path, lang: Lang, revision: &str) -> Result<Self> {
        ensure!(
            !revision.trim().is_empty() && !revision.starts_with('-'),
            "--since needs a Git revision such as main, HEAD or a commit"
        );
        let commit = |name: &str| -> Result<Option<String>> {
            let name = format!("{name}^{{commit}}");
            let output = git(root, &["rev-parse", "--verify", "--quiet", &name])?;
            Ok(output.status.success().then(|| text(&output.stdout)))
        };
        let inside = git(root, &["rev-parse", "--is-inside-work-tree"])?;
        ensure!(
            inside.status.success() && text(&inside.stdout) == "true",
            "--since needs a Git working tree at {}: {}",
            root.display(),
            text(&inside.stderr)
        );
        let target = commit(revision)?.with_context(|| {
            format!("unknown Git revision {revision:?}; fetch it first if this is a partial clone")
        })?;
        let head = commit("HEAD")?.context("--since needs at least one commit on HEAD")?;
        let merge_base = git(root, &["merge-base", &head, &target])?;
        ensure!(
            merge_base.status.success(),
            "HEAD and {revision:?} have no common commit; fetch more history if this is a shallow clone"
        );
        let base = text(&merge_base.stdout);

        let extensions = extensions(lang);
        let patterns: Vec<_> = extensions.iter().map(|ext| format!("*.{ext}")).collect();
        let mut args = vec![
            "-c",
            "core.quotePath=false",
            // Otherwise `git diff` rewrites the index; GIT_OPTIONAL_LOCKS does not stop it.
            "-c",
            "diff.autoRefreshIndex=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--text",
            "--unified=0",
            "--inter-hunk-context=0",
            "--find-renames",
            "--ignore-submodules=all",
            "--relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &base,
            "--",
        ];
        args.extend(patterns.iter().map(String::as_str));
        let mut lines = changed_lines(&checked(root, &args)?)?;
        let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        args.extend(patterns.iter().map(String::as_str));
        for path in checked(root, &args)?.split(|&byte| byte == 0) {
            if !path.is_empty() {
                lines.insert(utf8_path(path.to_vec())?, vec![(1, usize::MAX)]);
            }
        }
        let files = lines
            .into_iter()
            .map(|(path, lines)| {
                let bytes = std::fs::read(root.join(&path))
                    .with_context(|| format!("reading changed file {}", path.display()))?;
                let fingerprint = fingerprint(&bytes);
                Ok((path, ChangedFile { lines, fingerprint }))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            revision: revision.to_owned(),
            base,
            extensions,
            files,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn description(&self) -> String {
        format!(
            "lines changed since {} ({})",
            self.revision,
            &self.base[..self.base.len().min(12)]
        )
    }

    /// Whether the mutation touches a selected line. Discovery must have
    /// read the same bytes that Git compared, otherwise line numbers are meaningless.
    pub fn touches(&self, mutation: &Mutation) -> Result<bool> {
        let path = &mutation.file.path;
        ensure!(
            path.extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| self.extensions.contains(&ext)),
            "--since cannot compare {}: unexpected source file extension",
            path.display()
        );
        let Some(file) = self.files.get(path) else {
            return Ok(false);
        };
        ensure!(
            file.fingerprint == mutation.file.fingerprint,
            "{} changed while Mutie was starting; run it again",
            path.display()
        );
        Ok(file
            .lines
            .iter()
            .any(|&(first, last)| first <= mutation.end_line && mutation.line <= last))
    }
}

fn git(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut command = Command::new("git");
    command.current_dir(root).args(args);
    // Hooks export these for their own repository and index; use the project's.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command.output().context("running git for --since")
}

fn checked(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git(root, args)?;
    ensure!(
        output.status.success(),
        "git could not list changes for --since: {}",
        text(&output.stderr)
    );
    Ok(output.stdout)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn utf8_path(bytes: Vec<u8>) -> Result<PathBuf> {
    Ok(String::from_utf8(bytes)
        .context("--since does not support non-UTF-8 file names")?
        .into())
}

/// New-side line ranges from a zero-context patch. Content lines always start with
/// `+`, `-` or `\`, so `diff --git` and `@@` at column zero are real headers; `+++`
/// is a path only before a file's first hunk.
fn changed_lines(patch: &[u8]) -> Result<BTreeMap<PathBuf, Vec<Lines>>> {
    let mut files = BTreeMap::<PathBuf, Vec<_>>::new();
    let mut header = false;
    let mut path = None;
    // Lines around a removal, held until it turns out to remove more than blank lines.
    let mut around = None;
    for line in patch.split(|&byte| byte == b'\n') {
        let mut changed = None;
        if line.starts_with(b"diff --git ") {
            (header, path, around) = (true, None, None);
        } else if header && line.starts_with(b"+++ ") {
            path = new_path(&line[4..])?;
        } else if line.starts_with(b"@@ ") {
            header = false;
            let (start, count) = new_range(&String::from_utf8_lossy(line))
                .context("unrecognized git hunk header")?;
            if count == 0 {
                // Removed lines can't be mutated, so check the code they were next to.
                // `start` is the line before them, or zero at the top of the file.
                around = Some((start, start + 1));
            } else {
                (changed, around) = (Some((start, start + count - 1)), None);
            }
        } else if line.starts_with(b"-") && !line[1..].trim_ascii().is_empty() {
            // Deleted files have no new path, and nothing left to check.
            changed = around.take().filter(|_| path.is_some());
        }
        if let Some(lines) = changed {
            files
                .entry(path.clone().context("git hunk has no file name")?)
                .or_default()
                .push(lines);
        }
    }
    Ok(files)
}

/// Start and count from `@@ -a[,b] +start[,count] @@`.
fn new_range(header: &str) -> Option<(usize, usize)> {
    let new = header.split(' ').nth(2)?.strip_prefix('+')?;
    let (start, count) = new.split_once(',').unwrap_or((new, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

/// Git C-quotes names containing quotes, backslashes or control characters, and
/// ends names containing spaces with an unquoted tab.
fn new_path(name: &[u8]) -> Result<Option<PathBuf>> {
    let name = name.strip_suffix(b"\t").unwrap_or(name);
    if name == b"/dev/null" {
        return Ok(None);
    }
    let name = match name.strip_prefix(b"\"") {
        None => name.to_vec(),
        Some(quoted) => unquote(
            quoted
                .strip_suffix(b"\"")
                .context("unterminated git path")?,
        )?,
    };
    let name = name.strip_prefix(b"b/").context("unexpected git path")?;
    utf8_path(name.to_vec()).map(Some)
}

fn unquote(mut quoted: &[u8]) -> Result<Vec<u8>> {
    let mut name = Vec::with_capacity(quoted.len());
    while let Some((&byte, rest)) = quoted.split_first() {
        quoted = rest;
        if byte != b'\\' {
            name.push(byte);
            continue;
        }
        let (&escape, rest) = quoted.split_first().context("incomplete git path escape")?;
        quoted = rest;
        name.push(match escape {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            b'"' | b'\\' => escape,
            b'0'..=b'3' => {
                let digits = quoted.get(..2).context("incomplete git path escape")?;
                ensure!(
                    digits.iter().all(|digit| (b'0'..=b'7').contains(digit)),
                    "invalid git path escape"
                );
                quoted = &quoted[2..];
                (escape - b'0') * 64 + (digits[0] - b'0') * 8 + (digits[1] - b'0')
            }
            _ => bail!("invalid git path escape"),
        });
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutation::{self, Scope};
    use std::fs;

    struct Repository(tempfile::TempDir);
    impl Repository {
        fn new() -> Self {
            let repository = Self(tempfile::tempdir().unwrap());
            repository.git(&["init", "-q", "-b", "main"]);
            repository
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn write(&self, path: &str, source: &str) {
            let path = self.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .current_dir(self.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(status.status.success(), "{args:?}: {status:?}");
        }
        fn commit(&self) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", "change"]);
        }
        /// `file:line` of each selected mutation below `directory`.
        fn selected(&self, directory: &str, revision: &str) -> Result<Vec<String>> {
            let root = self.path().join(directory);
            let changes = Changes::load(&root, Lang::Go, revision)?;
            let mut files = Vec::new();
            let mut pending = vec![root.clone()];
            while let Some(directory) = pending.pop() {
                for entry in fs::read_dir(directory)? {
                    let path = entry?.path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if path.extension().is_some_and(|ext| ext == "go") {
                        files.push(path.strip_prefix(&root)?.to_owned());
                    }
                }
            }
            let mut selected = Vec::new();
            for mutation in mutation::discover(&root, files, &Scope::new(&[], &[])?)? {
                if changes.touches(&mutation)? {
                    selected.push(format!(
                        "{}:{}",
                        mutation.file.path.display(),
                        mutation.line
                    ));
                }
            }
            Ok(selected)
        }
    }

    const SOURCE: &str = "package p\n\nvar a = true\nvar b = true\nvar c = true\n";

    #[test]
    fn selects_committed_unstaged_and_untracked_lines_since_the_branch_point() -> Result<()> {
        let repository = Repository::new();
        repository.write("a.go", SOURCE);
        repository.write("main_only.go", SOURCE);
        repository.commit();
        assert_eq!(repository.selected("", "HEAD")?, Vec::<String>::new());
        assert!(Changes::load(repository.path(), Lang::Go, "main")?.is_empty());

        repository.git(&["switch", "-q", "-c", "feature"]);
        repository.write("a.go", &SOURCE.replace("a = true", "a = false"));
        repository.commit();
        // Later work on main is not this branch's change.
        repository.git(&["switch", "-q", "main"]);
        repository.write("main_only.go", &SOURCE.replace("true", "false"));
        repository.commit();
        repository.git(&["switch", "-q", "feature"]);
        assert_eq!(repository.selected("", "main")?, ["a.go:3"]);

        repository.write(
            "a.go",
            &SOURCE
                .replace("a = true", "a = false")
                .replace("c =", "d ="),
        );
        repository.write("new file.go", "package p\nvar e = true\n");
        repository.write("ignored.go", "package p\nvar f = true\n");
        repository.write(".gitignore", "ignored.go\n");
        assert_eq!(
            repository.selected("", "main")?,
            ["a.go:3", "a.go:5", "new file.go:2"]
        );
        assert_eq!(
            repository.selected("", "HEAD")?,
            ["a.go:5", "new file.go:2"]
        );
        Ok(())
    }

    #[test]
    fn handles_deletions_renames_subdirectories_and_hostile_diff_settings() -> Result<()> {
        let repository = Repository::new();
        repository.write("outside.go", SOURCE);
        repository.write("module/old.go", SOURCE);
        repository.write("module/deleted.go", SOURCE);
        repository.write("module/removed_line.go", SOURCE);
        repository.write("module/binary.go", SOURCE);
        repository.write("module/quo\"te é.go", SOURCE);
        repository.write(".gitattributes", "binary.go binary\n");
        repository.commit();
        for (key, value) in [
            ("diff.noprefix", "true"),
            ("diff.external", "false"),
            ("diff.interHunkContext", "9"),
            ("color.ui", "always"),
        ] {
            repository.git(&["config", key, value]);
        }
        repository.write("outside.go", &SOURCE.replace("true", "false"));
        repository.git(&["mv", "module/old.go", "module/renamed.go"]);
        repository.write(
            "module/renamed.go",
            &SOURCE.replace("b = true", "b = false"),
        );
        repository.git(&["rm", "-q", "module/deleted.go"]);
        repository.write(
            "module/removed_line.go",
            &SOURCE.replace("var b = true\n", ""),
        );
        repository.write("module/binary.go", &SOURCE.replace("a = true", "a = false"));
        repository.write(
            "module/quo\"te é.go",
            &SOURCE.replace("c = true", "c = false"),
        );
        assert_eq!(
            repository.selected("module", "HEAD")?,
            [
                "binary.go:3",
                "quo\"te é.go:5",
                "removed_line.go:3",
                "removed_line.go:4",
                "renamed.go:4"
            ]
        );
        Ok(())
    }

    #[test]
    fn removed_code_selects_the_lines_on_either_side() -> Result<()> {
        let repository = Repository::new();
        let lines = ["var a = true\n", "var b = true\n", "\n", "var c = true\n"];
        let source = |kept: &[usize]| {
            let kept: String = kept.iter().map(|&line| lines[line]).collect();
            format!("package p\n{kept}")
        };
        repository.write("a.go", &source(&[0, 1, 2, 3]));
        repository.commit();
        for (kept, selected) in [
            (&[1, 2, 3][..], &["a.go:2"][..]),
            (&[0, 2, 3], &["a.go:2"]),
            (&[0, 3], &["a.go:2", "a.go:3"]),
            (&[0, 1, 2], &[]),
            (&[0, 1], &["a.go:3"]),
            // Only a blank line went away.
            (&[0, 1, 3], &[]),
            (&[], &[]),
        ] {
            repository.write("a.go", &source(kept));
            assert_eq!(repository.selected("", "HEAD")?, selected, "{kept:?}");
        }
        repository.write("a.go", "");
        assert_eq!(repository.selected("", "HEAD")?, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn leaves_the_index_alone_and_rejects_unusable_revisions() -> Result<()> {
        let repository = Repository::new();
        repository.write("a.go", SOURCE);
        assert!(
            repository
                .selected("", "main")
                .unwrap_err()
                .to_string()
                .contains("unknown Git revision")
        );
        repository.commit();
        // Identical bytes with a new timestamp make an ordinary `git diff` refresh
        // and rewrite the index.
        let source = fs::File::options()
            .write(true)
            .open(repository.path().join("a.go"))?;
        source.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))?;
        let index = fs::read(repository.path().join(".git/index"))?;
        repository.selected("", "HEAD")?;
        assert_eq!(fs::read(repository.path().join(".git/index"))?, index);
        for revision in ["missing", "", " ", "--output=stolen"] {
            assert!(repository.selected("", revision).is_err(), "{revision:?}");
        }
        assert!(!repository.path().join("stolen").exists());
        let plain = tempfile::tempdir()?;
        let error = Changes::load(plain.path(), Lang::Go, "main").unwrap_err();
        assert!(error.to_string().contains("Git working tree"), "{error}");
        let other = Repository::new();
        other.write("other.go", SOURCE);
        other.commit();
        let remote = other.path().to_str().unwrap();
        repository.git(&["fetch", "-q", remote, "main:unrelated"]);
        let error = repository.selected("", "unrelated").unwrap_err();
        assert!(error.to_string().contains("no common commit"), "{error}");
        Ok(())
    }

    #[test]
    fn rejects_sources_edited_after_the_comparison() -> Result<()> {
        let repository = Repository::new();
        repository.write("a.go", SOURCE);
        repository.commit();
        repository.write("a.go", &SOURCE.replace("a = true", "a = false"));
        let changes = Changes::load(repository.path(), Lang::Go, "HEAD")?;
        repository.write("a.go", &format!("{SOURCE}var z = true\n"));
        let found = mutation::discover(
            repository.path(),
            vec!["a.go".into()],
            &Scope::new(&[], &[])?,
        )?;
        let error = changes.touches(&found[0]).unwrap_err();
        assert!(error.to_string().contains("changed while"), "{error}");
        Ok(())
    }

    #[test]
    fn patch_content_cannot_imitate_headers() -> Result<()> {
        let patch = b"diff --git a/a.go b/a.go\n--- a/a.go\n+++ b/a.go\n@@ -1,2 +1,2 @@ x\n--- a/fake\n-@@ -1 +9 @@\n+++ b/fake.go\n+@@ -1 +9 @@\n@@ -9 +8,0 @@\n-gone\n";
        let files = changed_lines(patch)?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[Path::new("a.go")], [(1, 2), (8, 9)]);
        assert_eq!(unquote(b"a\\\\b\\\"\\303\\251\\t")?, "a\\b\"é\t".as_bytes());
        for invalid in [&b"\\"[..], b"\\x", b"\\39", b"\\389"] {
            assert!(unquote(invalid).is_err());
        }
        Ok(())
    }
}

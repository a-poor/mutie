use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::{cancellation::Cancellation, workspace_metrics::WorkspaceMeasurement};

/// Owns only temporary data. The input working tree is never a mutation target.
pub struct Workspace {
    directory: TempDir,
}

impl Workspace {
    #[cfg(test)]
    pub fn new(source: &Path) -> Result<Self> {
        Self::new_excluding(source, &[])
    }

    #[cfg(test)]
    pub fn new_excluding(source: &Path, excluded: &[PathBuf]) -> Result<Self> {
        Self::create(source, excluded, &Cancellation::default())
    }

    pub fn create(
        source: &Path,
        excluded: &[PathBuf],
        cancellation: &Cancellation,
    ) -> Result<Self> {
        Self::create_measured(source, excluded, cancellation).0
    }

    pub fn create_measured(
        source: &Path,
        excluded: &[PathBuf],
        cancellation: &Cancellation,
    ) -> (Result<Self>, WorkspaceMeasurement) {
        Self::create_using(source, excluded, cancellation, &mut |from, to| {
            reflink_copy::reflink_or_copy(from, to)
        })
    }

    fn create_using(
        source: &Path,
        excluded: &[PathBuf],
        cancellation: &Cancellation,
        copier: &mut impl FnMut(&Path, &Path) -> std::io::Result<Option<u64>>,
    ) -> (Result<Self>, WorkspaceMeasurement) {
        WorkspaceMeasurement::measure(|measurement| {
            cancellation.check()?;
            // Go and symlink resolution return physical paths. Keep workspace paths
            // physical too (not macOS's /var alias for /private/var).
            let temporary_root = std::env::temp_dir()
                .canonicalize()
                .context("resolving temporary workspace directory")?;
            measurement.temporary_root = Some(temporary_root.clone());
            let directory = tempfile::Builder::new()
                .prefix("mutie-")
                .tempdir_in(temporary_root)?;
            ensure!(
                !directory.path().canonicalize()?.starts_with(source),
                "temporary directory is inside the module; set TMPDIR to a directory outside it"
            );
            let workspace = Self { directory };
            let destination = workspace.path();
            DirectoryCopy {
                excluded,
                cancellation,
                measurement,
                copier,
                previous: None,
                edited: false,
            }
            .copy(source, &destination, source, &destination)?;
            Ok(workspace)
        })
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.directory.path().join("repo")
    }

    /// Restore the entire workspace, including files changed or created by tests.
    #[cfg(test)]
    pub fn reset(&self, source: &Path, cancellation: &Cancellation) -> Result<()> {
        self.reset_measured(source, Keep::Nothing, cancellation).0
    }

    pub fn reset_measured(
        &self,
        source: &Path,
        keep: Keep,
        cancellation: &Cancellation,
    ) -> (Result<()>, WorkspaceMeasurement) {
        self.reset_using(source, keep, cancellation, &mut |from, to| {
            reflink_copy::reflink_or_copy(from, to)
        })
    }

    fn reset_using(
        &self,
        source: &Path,
        keep: Keep,
        cancellation: &Cancellation,
        copier: &mut impl FnMut(&Path, &Path) -> std::io::Result<Option<u64>>,
    ) -> (Result<()>, WorkspaceMeasurement) {
        WorkspaceMeasurement::measure(|measurement| {
            cancellation.check()?;
            measurement.temporary_root = self.directory.path().parent().map(Path::to_owned);
            let destination = self.path();
            if keep == Keep::Unchanged {
                return DirectoryCopy {
                    excluded: &[],
                    cancellation,
                    measurement,
                    copier,
                    previous: None,
                    edited: true,
                }
                .restore(source, &destination, source, &destination);
            }
            let keep_packages = keep == Keep::Packages;
            let previous = self.directory.path().join("previous");
            if previous.exists() {
                fs::remove_dir_all(&previous).context("could not reset temporary workspace")?;
            }
            if destination.exists() {
                if keep_packages {
                    fs::rename(&destination, &previous)
                } else {
                    fs::remove_dir_all(&destination)
                }
                .context("could not reset temporary workspace")?;
            }
            DirectoryCopy {
                excluded: &[],
                cancellation,
                measurement,
                copier,
                previous: keep_packages.then_some(previous.as_path()),
                edited: false,
            }
            .copy(source, &destination, source, &destination)?;
            if previous.exists() {
                fs::remove_dir_all(&previous).context("could not reset temporary workspace")?;
            }
            Ok(())
        })
    }
}

/// What a reset leaves in place. Everything else matches the source again either way.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// Copy the whole project again.
    Nothing,
    /// Move installed `node_modules` into the new copy. They are far larger than the
    /// project and tests rarely write there, apart from tool caches, which are still
    /// restored.
    Packages,
    /// Put back only what changed, like someone undoing an edit, so that Cargo can tell
    /// what needs rebuilding.
    Unchanged,
}

struct DirectoryCopy<'a, C> {
    excluded: &'a [PathBuf],
    cancellation: &'a Cancellation,
    measurement: &'a mut WorkspaceMeasurement,
    copier: &'a mut C,
    /// An earlier copy whose installed packages can be moved instead of copied.
    previous: Option<&'a Path>,
    /// Date copied files as edited now. Otherwise a restored file keeps its original
    /// date, and Cargo would go on using what it built from the mutated one.
    edited: bool,
}

/// Directories in `node_modules` that test tools write to.
const PACKAGE_CACHES: &[&str] = &[".vite", ".vite-temp", ".vitest", ".cache"];

impl<C: FnMut(&Path, &Path) -> std::io::Result<Option<u64>>> DirectoryCopy<'_, C> {
    fn copy(
        &mut self,
        source: &Path,
        destination: &Path,
        root: &Path,
        copy_root: &Path,
    ) -> Result<()> {
        self.cancellation.check()?;
        fs::create_dir_all(destination)?;
        for entry in
            fs::read_dir(source).with_context(|| format!("reading {}", source.display()))?
        {
            let entry = entry?;
            self.cancellation.check()?;
            if entry.file_name() == ".git" {
                continue;
            }
            let from = entry.path();
            if self.excluded.contains(&from) {
                continue;
            }
            let to = destination.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if entry.file_name() == "node_modules"
                    && self.move_packages(&from, &to, root, copy_root)?
                {
                    continue;
                }
                self.copy(&from, &to, root, copy_root)?;
            } else if kind.is_file() {
                self.copy_file(&from, &to)?;
            } else if kind.is_symlink() {
                if from
                    .canonicalize()
                    .is_ok_and(|target| self.excluded.iter().any(|path| target.starts_with(path)))
                {
                    continue;
                }
                copy_symlink(&from, &to, root, copy_root)?;
            } else {
                bail!(
                    "cannot copy special file {} into a workspace",
                    from.display()
                );
            }
        }
        Ok(())
    }

    fn copy_file(&mut self, from: &Path, to: &Path) -> Result<()> {
        let copied =
            (self.copier)(from, to).with_context(|| format!("copying {}", from.display()))?;
        self.measurement.copies.record(copied);
        if self.edited {
            fs::File::open(to)
                .and_then(|file| file.set_modified(SystemTime::now()))
                .with_context(|| format!("dating {}", to.display()))?;
        }
        fs::set_permissions(to, fs::metadata(from)?.permissions())?;
        Ok(())
    }

    /// Make `destination` match `source`, touching only what differs.
    fn restore(
        &mut self,
        source: &Path,
        destination: &Path,
        root: &Path,
        copy_root: &Path,
    ) -> Result<()> {
        self.cancellation.check()?;
        let reset = || format!("could not reset {}", destination.display());
        for entry in fs::read_dir(destination).with_context(reset)? {
            let entry = entry?;
            let original = fs::symlink_metadata(source.join(entry.file_name()));
            let kind = entry.file_type()?;
            // Links are always made again; the copy's can differ from the source's.
            if original.is_ok_and(|original| original.file_type() == kind && !kind.is_symlink()) {
                continue;
            }
            if kind.is_dir() {
                fs::remove_dir_all(entry.path())
            } else {
                fs::remove_file(entry.path())
            }
            .with_context(reset)?;
        }
        for entry in
            fs::read_dir(source).with_context(|| format!("reading {}", source.display()))?
        {
            let entry = entry?;
            self.cancellation.check()?;
            let (from, to) = (entry.path(), destination.join(entry.file_name()));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if to.exists() {
                    self.restore(&from, &to, root, copy_root)?;
                } else {
                    self.copy(&from, &to, root, copy_root)?;
                }
            } else if kind.is_symlink() {
                copy_symlink(&from, &to, root, copy_root)?;
            } else if !to.exists() || !same_file(&from, &to)? {
                if to.exists() {
                    fs::remove_file(&to).with_context(reset)?;
                }
                self.copy_file(&from, &to)?;
            }
        }
        Ok(())
    }

    fn move_packages(
        &mut self,
        from: &Path,
        to: &Path,
        root: &Path,
        copy_root: &Path,
    ) -> Result<bool> {
        let Some(previous) = self.previous else {
            return Ok(false);
        };
        let installed = previous.join(from.strip_prefix(root)?);
        if !fs::symlink_metadata(&installed).is_ok_and(|metadata| metadata.is_dir()) {
            return Ok(false);
        }
        fs::rename(&installed, to)
            .with_context(|| format!("moving installed packages to {}", to.display()))?;
        for cache in PACKAGE_CACHES {
            let (original, used) = (from.join(cache), to.join(cache));
            if used.exists() {
                fs::remove_dir_all(&used)
                    .with_context(|| format!("removing tool cache {}", used.display()))?;
            }
            if original.is_dir() {
                self.copy(&original, &used, root, copy_root)?;
            }
        }
        Ok(true)
    }
}

/// Same contents and permissions. Dates can't be trusted: tests can set them.
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    let (one, two) = (fs::metadata(left)?, fs::metadata(right)?);
    if one.len() != two.len() || one.permissions() != two.permissions() {
        return Ok(false);
    }
    let open = |path: &Path| {
        fs::File::open(path)
            .map(BufReader::new)
            .with_context(|| format!("reading {}", path.display()))
    };
    let (mut left, mut right) = (open(left)?, open(right)?);
    loop {
        let (one, two) = (left.fill_buf()?, right.fill_buf()?);
        let count = one.len().min(two.len());
        if one[..count] != two[..count] {
            return Ok(false);
        }
        if count == 0 {
            return Ok(one.len() == two.len());
        }
        left.consume(count);
        right.consume(count);
    }
}

fn copy_symlink(from: &Path, to: &Path, root: &Path, copy_root: &Path) -> Result<()> {
    let resolved = from
        .canonicalize()
        .with_context(|| format!("resolving symlink {}", from.display()))?;
    let relative = resolved.strip_prefix(root).with_context(|| {
        format!(
            "symlink {} points outside the module; external symlinks are not supported",
            from.display()
        )
    })?;
    let target = fs::read_link(from)?;
    // Absolute internal links must point into this copy, never the input tree.
    let target = if target.is_absolute() {
        copy_root.join(relative)
    } else {
        target
    };
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, to)?;
    #[cfg(windows)]
    if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)?;
    } else {
        std::os::windows::fs::symlink_file(target, to)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_metrics::OperationStatus;

    #[test]
    fn measured_copies_distinguish_reflinks_empty_fallbacks_and_exclusions() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::create_dir(source.path().join("nested"))?;
        fs::create_dir(source.path().join(".git"))?;
        fs::create_dir(source.path().join("reports"))?;
        fs::write(source.path().join("clone"), "original")?;
        fs::write(source.path().join("nested/fallback"), "copied")?;
        fs::write(source.path().join("nested/empty"), "")?;
        fs::write(source.path().join(".git/config"), "excluded")?;
        fs::write(source.path().join("reports/report"), "excluded")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("clone", source.path().join("link"))?;
        // Simulate both library return variants, independently of the host filesystem.
        let (result, measured) = Workspace::create_using(
            source.path(),
            &[source.path().join("reports")],
            &Cancellation::default(),
            &mut |from, to| {
                let bytes = fs::copy(from, to)?;
                Ok(if from.file_name().unwrap() == "clone" {
                    None
                } else {
                    Some(bytes)
                })
            },
        );
        let workspace = result?;
        assert_eq!(measured.status, OperationStatus::Completed);
        assert_eq!(measured.copies.reflink_files, 1);
        assert_eq!(measured.copies.copied_files, 2);
        assert_eq!(measured.copies.copied_bytes, 6);
        assert!(measured.duration_seconds.is_finite() && measured.duration_seconds >= 0.0);
        assert_eq!(
            measured.temporary_root,
            Some(std::env::temp_dir().canonicalize()?)
        );
        assert!(!workspace.path().join(".git").exists());
        assert!(!workspace.path().join("reports").exists());
        fs::write(workspace.path().join("clone"), "changed")?;
        assert_eq!(fs::read_to_string(source.path().join("clone"))?, "original");
        Ok(())
    }

    #[test]
    fn failed_and_cancelled_copies_keep_partial_counts_and_clean_up() -> Result<()> {
        for interrupt in [false, true] {
            let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
            for name in ["a", "b", "c"] {
                fs::write(source.path().join(name), "abc")?;
            }
            let cancellation = Cancellation::default();
            let mut destination = None;
            let mut calls = 0;
            let (result, measured) =
                Workspace::create_using(source.path(), &[], &cancellation, &mut |from, to| {
                    calls += 1;
                    destination = to.parent().map(Path::to_owned);
                    if calls == 2 {
                        return Err(std::io::Error::other("injected copy failure"));
                    }
                    let bytes = fs::copy(from, to)?;
                    if interrupt {
                        cancellation.cancel();
                    }
                    Ok(Some(bytes))
                });
            assert!(result.is_err());
            assert_eq!(
                measured.status,
                if interrupt {
                    OperationStatus::Interrupted
                } else {
                    OperationStatus::Failed
                }
            );
            assert_eq!(measured.copies.copied_files, 1);
            assert_eq!(measured.copies.copied_bytes, 3);
            assert_eq!(measured.copies.reflink_files, 0);
            assert!(!destination.unwrap().exists());
            for name in ["a", "b", "c"] {
                assert_eq!(fs::read_to_string(source.path().join(name))?, "abc");
            }
        }
        Ok(())
    }

    #[test]
    fn reset_measurements_cover_deletion_recopy_and_removal_errors() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::write(source.path().join("source"), "pristine")?;
        let workspace = Workspace::new(source.path())?;
        fs::write(workspace.path().join("source"), "mutated")?;
        fs::write(workspace.path().join("test-artifact"), "side effect")?;
        let (result, measured) = workspace.reset_using(
            source.path(),
            Keep::Nothing,
            &Cancellation::default(),
            &mut |from, to| fs::copy(from, to).map(Some),
        );
        result?;
        assert_eq!(measured.status, OperationStatus::Completed);
        assert_eq!(measured.copies.copied_files, 1);
        assert_eq!(measured.copies.copied_bytes, 8);
        assert!(!workspace.path().join("test-artifact").exists());
        assert_eq!(
            fs::read_to_string(workspace.path().join("source"))?,
            "pristine"
        );
        // A plain file at the workspace directory forces remove_dir_all to fail.
        fs::remove_dir_all(workspace.path())?;
        fs::write(workspace.path(), "not a directory")?;
        let (result, measured) =
            workspace.reset_measured(source.path(), Keep::Nothing, &Cancellation::default());
        assert!(result.is_err());
        assert_eq!(measured.status, OperationStatus::Failed);
        assert_eq!(
            measured.copies.reflink_files + measured.copies.copied_files,
            0
        );
        assert_eq!(
            fs::read_to_string(source.path().join("source"))?,
            "pristine"
        );
        Ok(())
    }

    #[test]
    fn report_directories_are_omitted_from_snapshots() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::write(source.path().join("code.go"), "original")?;
        let excluded = vec![
            source.path().join(".mutie"),
            source.path().join("artifacts/reports"),
        ];
        for directory in &excluded {
            fs::create_dir_all(directory)?;
            fs::write(directory.join("previous-run"), "report")?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("artifacts/reports", source.path().join("report-link"))?;
        let workspace = Workspace::new_excluding(source.path(), &excluded)?;
        assert!(workspace.path().join("code.go").is_file());
        assert!(!workspace.path().join(".mutie").exists());
        assert!(!workspace.path().join("artifacts/reports").exists());
        assert!(!workspace.path().join("report-link").exists());
        Ok(())
    }

    #[test]
    fn resets_can_keep_installed_packages_but_restore_everything_else() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let write = |root: &Path, name: &str, text: &str| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        for name in [
            "src/a.ts",
            "node_modules/tool/index.js",
            "node_modules/.vite/cache.json",
            "packages/one/a.ts",
            "packages/one/node_modules/dep/index.js",
        ] {
            write(source.path(), name, "original");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("../packages/one", source.path().join("node_modules/one"))?;
        let workspace = Workspace::new(source.path())?;
        let root = workspace.path();
        for name in [
            "src/a.ts",
            "node_modules/.vite/cache.json",
            "packages/one/a.ts",
            "node_modules/.vitest/results.json",
            "src/artifact",
        ] {
            write(&root, name, "changed by a test");
        }
        let mut copied = Vec::new();
        workspace
            .reset_using(
                source.path(),
                Keep::Packages,
                &Cancellation::default(),
                &mut |from, to| {
                    copied.push(from.strip_prefix(source.path()).unwrap().to_owned());
                    fs::copy(from, to).map(Some)
                },
            )
            .0?;
        copied.sort();
        // Only the project's own files and the tool cache are copied again.
        assert_eq!(
            copied,
            [
                "node_modules/.vite/cache.json",
                "packages/one/a.ts",
                "src/a.ts"
            ]
            .map(PathBuf::from)
        );
        let read = |name: &str| fs::read_to_string(root.join(name));
        for name in [
            "src/a.ts",
            "node_modules/tool/index.js",
            "node_modules/.vite/cache.json",
            "packages/one/a.ts",
            "packages/one/node_modules/dep/index.js",
        ] {
            assert_eq!(read(name)?, "original", "{name}");
        }
        #[cfg(unix)]
        assert_eq!(read("node_modules/one/a.ts")?, "original");
        assert!(!root.join("src/artifact").exists());
        assert!(!root.join("node_modules/.vitest").exists());
        assert!(!workspace.directory.path().join("previous").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_files_stay_put_and_restored_ones_count_as_edited() -> Result<()> {
        use std::{
            os::unix::fs::{PermissionsExt, symlink},
            time::Duration,
        };
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let old = SystemTime::now() - Duration::from_secs(1_000_000);
        for name in [
            "same.rs",
            "mutated.rs",
            "same-size.rs",
            "mode.sh",
            "gone/deep/a.rs",
            "became-directory",
        ] {
            let path = source.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, "original")?;
            fs::File::open(&path)?.set_modified(old)?;
        }
        fs::create_dir(source.path().join("became-file"))?;
        symlink("same.rs", source.path().join("link"))?;
        let workspace = Workspace::new(source.path())?;
        let root = workspace.path();
        for name in ["same.rs", "gone/deep/a.rs"] {
            fs::File::open(root.join(name))?.set_modified(old)?; // plain copies lose it
        }
        fs::write(root.join("mutated.rs"), "mutated")?;
        fs::write(root.join("same-size.rs"), "ORIGINAL")?;
        // A test can also hide an edit behind the original date.
        fs::File::open(root.join("same-size.rs"))?.set_modified(old)?;
        fs::set_permissions(root.join("mode.sh"), fs::Permissions::from_mode(0o700))?;
        fs::remove_dir_all(root.join("gone"))?;
        fs::remove_file(root.join("became-directory"))?;
        fs::create_dir_all(root.join("became-directory/inside"))?;
        fs::remove_dir(root.join("became-file"))?;
        fs::write(root.join("became-file"), "")?;
        fs::remove_file(root.join("link"))?;
        symlink("mutated.rs", root.join("link"))?;
        fs::create_dir_all(root.join("artifacts/deep"))?;
        fs::write(root.join("artifact"), "left by a test")?;
        let started = SystemTime::now() - Duration::from_secs(5);
        let (result, measured) =
            workspace.reset_measured(source.path(), Keep::Unchanged, &Cancellation::default());
        result?;
        assert_eq!(
            measured.copies.reflink_files + measured.copies.copied_files,
            5
        );
        for name in [
            "mutated.rs",
            "same-size.rs",
            "mode.sh",
            "gone/deep/a.rs",
            "became-directory",
        ] {
            assert_eq!(fs::read_to_string(root.join(name))?, "original", "{name}");
            assert!(
                fs::metadata(root.join(name))?.modified()? > started,
                "{name}"
            );
        }
        assert!(fs::metadata(root.join("same.rs"))?.modified()? < started);
        assert_eq!(
            fs::metadata(root.join("mode.sh"))?.permissions(),
            fs::metadata(source.path().join("mode.sh"))?.permissions()
        );
        assert!(root.join("became-file").is_dir());
        assert_eq!(fs::read_link(root.join("link"))?, Path::new("same.rs"));
        let names = |path: &Path| -> Result<std::collections::BTreeSet<_>> {
            Ok(fs::read_dir(path)?
                .map(|entry| Ok(entry?.file_name()))
                .collect::<std::io::Result<_>>()?)
        };
        assert_eq!(names(&root)?, names(source.path())?);
        Ok(())
    }

    #[test]
    fn reset_restores_files_and_removes_test_artifacts_without_touching_input() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::write(source.path().join("code.go"), "original")?;
        fs::create_dir(source.path().join(".git"))?;
        fs::write(source.path().join(".git/config"), "private")?;
        let workspace = Workspace::new(source.path())?;
        assert!(!workspace.path().join(".git").exists());
        fs::write(workspace.path().join("code.go"), "mutated")?;
        fs::write(workspace.path().join("artifact"), "test output")?;
        assert_eq!(
            fs::read_to_string(source.path().join("code.go"))?,
            "original"
        );
        workspace.reset(source.path(), &Cancellation::default())?;
        assert_eq!(
            fs::read_to_string(workspace.path().join("code.go"))?,
            "original"
        );
        assert!(!workspace.path().join("artifact").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn internal_symlinks_stay_in_copy_and_external_links_are_rejected() -> Result<()> {
        let source = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::write(source.path().join("data"), "original")?;
        std::os::unix::fs::symlink(source.path().join("data"), source.path().join("link"))?;
        let workspace = Workspace::new(source.path())?;
        assert_eq!(workspace.path(), workspace.path().canonicalize()?);
        let worker = Workspace::new(&workspace.path())?;
        assert_eq!(fs::read_to_string(worker.path().join("link"))?, "original");
        fs::write(workspace.path().join("link"), "changed")?;
        assert_eq!(fs::read_to_string(source.path().join("data"))?, "original");
        assert_eq!(
            fs::read_to_string(workspace.path().join("data"))?,
            "changed"
        );
        let outside = tempfile::NamedTempFile::new()?;
        std::os::unix::fs::symlink(outside.path(), source.path().join("external"))?;
        assert!(Workspace::new(source.path()).is_err());
        Ok(())
    }
}

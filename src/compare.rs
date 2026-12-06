//! Build two pinned Git trees and attach the same comparison to both captures.

mod diff;

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use build_graph::graph::{GitChangedFile, GitComparison, GitRevision, GitSide};
use camino::Utf8Path;
use clap::Args;

use crate::{CommonArgs, ExtractScope, build_and_extract_scoped};

#[derive(Args)]
pub struct CompareArgs {
    /// Local Git ref or commit for the base capture.
    #[arg(long)]
    base: String,
    /// Local Git ref or commit for the head capture.
    #[arg(long, default_value = "HEAD")]
    head: String,
    #[command(flatten)]
    common: CommonArgs,
    /// Cargo build arguments applied to both captures.
    #[arg(last = true)]
    cargo_args: Vec<String>,
}

#[derive(Clone)]
pub struct BranchCapture {
    checkout: PathBuf,
    data: GitComparison,
}

impl BranchCapture {
    pub fn for_workspace(&self, workspace: &Path) -> Result<GitComparison> {
        let path = workspace
            .strip_prefix(&self.checkout)
            .context("the captured Cargo workspace must be inside the selected Git tree")?;
        let mut comparison = self.data.clone();
        comparison.workspace_path = slash_path(path)?;
        Ok(comparison)
    }
}

pub fn run(args: CompareArgs) -> Result<()> {
    ensure!(
        !args
            .cargo_args
            .iter()
            .any(|arg| arg == "--target-dir" || arg.starts_with("--target-dir=")),
        "pass --target-dir before -- to select a parent for the two isolated Cargo targets"
    );
    let cwd = std::env::current_dir()?.canonicalize()?;
    let root = PathBuf::from(git_text(&cwd, &["rev-parse", "--show-toplevel"])?).canonicalize()?;
    let manifest = manifest_path(&cwd, &root, args.common.manifest_path.as_deref())?;
    let base = resolve(&root, args.base)?;
    let head = resolve(&root, args.head)?;
    let patch = git(
        &root,
        &[
            "diff",
            "--raw",
            "-z",
            "--patch",
            "--no-color",
            "--submodule=short",
            "--unified=3",
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            &base.commit,
            &head.commit,
            "--",
        ],
    )?;
    let (files, edits) = diff::parse(&patch)?;

    let output_path = args.common.out.as_ref().map_or_else(
        || root.join("target/build-graph-compare"),
        |path| cwd.join(path),
    );
    let output = ComparisonOutput::create(output_path)?;
    let scratch = tempfile::tempdir()?;
    let target_parent = args.common.target_dir.as_ref().map(|path| cwd.join(path));
    let custom_targets = target_parent
        .map(|path| {
            std::fs::create_dir_all(&path)?;
            tempfile::tempdir_in(path)
        })
        .transpose()?;
    let targets = custom_targets.as_ref().unwrap_or(&scratch).path();
    let hooks = scratch.path().join("empty-hooks");
    std::fs::create_dir(&hooks)?;
    let data = GitComparison {
        base,
        head,
        side: GitSide::Base,
        workspace_path: String::new(),
        files,
        delta: None,
    };

    let mut common = args.common;
    #[cfg(feature = "rustc-driver")]
    if let Some(path) = &mut common.driver_bin {
        *path = utf8(&cwd.join(&*path))?.to_owned();
    }
    for (side, revision, label) in [
        (GitSide::Base, &data.base, "base"),
        (GitSide::Head, &data.head, "head"),
    ] {
        eprintln!(
            "[build-graph] comparing {label} {} ({})",
            revision.reference, revision.commit
        );
        let checkout = Worktree::add(&root, scratch.path().join(label), &hooks, &revision.commit)?;
        let capture_path = if matches!(side, GitSide::Base) {
            output.path.join("base")
        } else {
            output.path.clone()
        };
        let manifest = checkout.path.join(&manifest);
        let target = targets.join(label).join("target");
        let target = utf8(&target)?;
        common.manifest_path = Some(utf8(&manifest)?.to_owned());
        common.target_dir = Some(target.to_owned());
        common.out = Some(utf8(&capture_path)?.to_owned());
        let mut comparison = data.clone();
        comparison.side = side;
        common.branch_capture = Some(BranchCapture {
            checkout: checkout.path.clone(),
            data: comparison,
        });

        // Cargo reads branch-specific configuration from its working directory.
        let mut cargo_args = vec!["--target-dir".to_owned(), target.to_owned()];
        cargo_args.extend(args.cargo_args.iter().cloned());
        std::env::set_current_dir(manifest.parent().context("manifest parent unavailable")?)?;
        let result = build_and_extract_scoped(
            &common,
            &cargo_args,
            true,
            None,
            ExtractScope::StrictCapture,
        );
        std::env::set_current_dir(&cwd)?;
        result.with_context(|| format!("capturing {label} {}", revision.reference))?;
    }
    diff::write_maps(&output.path, &edits, common.compress)?;
    let page = output.publish();
    println!("{}", page.display());
    Ok(())
}

// Strict captures store absolute native artifact paths under their output directory.
struct ComparisonOutput {
    path: PathBuf,
    published: bool,
}

impl ComparisonOutput {
    fn create(path: PathBuf) -> Result<Self> {
        let parent = path
            .parent()
            .context("the comparison needs an output directory")?;
        std::fs::create_dir_all(parent)?;
        std::fs::create_dir(&path).with_context(|| {
            format!(
                "comparison requires a new output directory at {}",
                path.display()
            )
        })?;
        Ok(Self {
            path,
            published: false,
        })
    }

    fn publish(mut self) -> PathBuf {
        self.published = true;
        self.path.join("graph.html")
    }
}

impl Drop for ComparisonOutput {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!("[build-graph] incomplete comparison cleanup: {error}");
        }
    }
}

fn manifest_path(cwd: &Path, root: &Path, supplied: Option<&str>) -> Result<PathBuf> {
    let manifest = match supplied {
        Some(path) => cwd.join(path),
        None => cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .map(|dir| dir.join("Cargo.toml"))
            .find(|manifest| manifest.is_file())
            .unwrap_or_else(|| root.join("Cargo.toml")),
    };
    let mut normalized = PathBuf::new();
    for component in manifest.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(component),
        }
    }
    let relative = normalized
        .strip_prefix(root)
        .context("--manifest-path must be inside the Git repository")?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "--manifest-path must use a path within the repository without parent traversal"
    );
    Ok(relative.to_path_buf())
}

struct Worktree<'a> {
    repo: &'a Path,
    path: PathBuf,
}

impl<'a> Worktree<'a> {
    fn add(repo: &'a Path, path: PathBuf, hooks: &Path, commit: &str) -> Result<Self> {
        let hooks = format!("core.hooksPath={}", utf8(hooks)?);
        let mut checkout = Self { repo, path };
        git(
            repo,
            &[
                "-c",
                &hooks,
                "worktree",
                "add",
                "--detach",
                "--quiet",
                utf8(&checkout.path)?,
                commit,
            ],
        )
        .context("creating a temporary detached Git worktree")?;
        checkout.path = checkout.path.canonicalize()?;
        Ok(checkout)
    }
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        if !self.path.exists() {
            return;
        }
        if let Err(error) = git(
            self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                &self.path.to_string_lossy(),
            ],
        ) {
            eprintln!("[build-graph] temporary worktree cleanup: {error}");
        }
    }
}

fn utf8(path: &Path) -> Result<&str> {
    Utf8Path::from_path(path)
        .map(Utf8Path::as_str)
        .context("build paths must be UTF-8")
}

fn slash_path(path: &Path) -> Result<String> {
    path.iter()
        .map(|part| part.to_str().context("Git paths must be UTF-8"))
        .collect::<Result<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(repo)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_NAMESPACE")
        .stdin(Stdio::null())
        .output()
        .context("running local Git")?;
    ensure!(
        output.status.success(),
        "Git failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(repo, args)?)
        .context("Git output must be UTF-8")?
        .trim_end_matches(['\n', '\r'])
        .to_owned())
}

fn resolve(repo: &Path, reference: String) -> Result<GitRevision> {
    let selector = format!("{reference}^{{commit}}");
    let commit = git_text(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &selector],
    )
    .with_context(|| format!("resolving local Git ref {reference:?}"))?;
    ensure!(
        [40, 64].contains(&commit.len()) && commit.bytes().all(|ch| ch.is_ascii_hexdigit()),
        "Git did not return a full commit ID"
    );
    Ok(GitRevision { reference, commit })
}

fn changed_files(bytes: &[u8]) -> Result<Vec<GitChangedFile>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::str::from_utf8(bytes).context("changed Git paths must be UTF-8")?;
    let mut fields = text
        .strip_suffix('\0')
        .context("unterminated Git path list")?
        .split('\0');
    fn path<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Result<String> {
        Ok(fields
            .next()
            .filter(|value| !value.is_empty())
            .context("missing changed path")?
            .to_string())
    }
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let file = path(&mut fields)?;
        let code = status.rsplit_once(' ').map_or(status, |(_, code)| code);
        let (status, before, after) = match code.as_bytes().first() {
            Some(b'A') => ("added", None, Some(file)),
            Some(b'D') => ("deleted", Some(file), None),
            Some(b'R') => ("renamed", Some(file), Some(path(&mut fields)?)),
            Some(b'C') => ("copied", Some(file), Some(path(&mut fields)?)),
            Some(b'M' | b'T') => ("modified", Some(file.clone()), Some(file)),
            _ => bail!("unsupported Git change status {status:?}"),
        };
        files.push(GitChangedFile {
            status: status.to_owned(),
            before,
            after,
            patch: None,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_diff_paths_preserve_tabs_and_both_sides_of_renames() {
        let value = changed_files(
            b"M\0src/with\ttab.rs\0R100\0src/old.rs\0src/new.rs\0D\0gone.rs\0A\0added.rs\0",
        )
        .unwrap();
        assert_eq!(value[0].after.as_deref(), Some("src/with\ttab.rs"));
        assert_eq!(value[1].before.as_deref(), Some("src/old.rs"));
        assert_eq!(value[1].after.as_deref(), Some("src/new.rs"));
        assert!(value[2].after.is_none());
        assert!(value[3].before.is_none());
        assert!(changed_files(b"R100\0missing.rs\0").is_err());
    }
}

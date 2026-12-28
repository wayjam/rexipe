use crate::model::source::{validate_branch_name, VersionSpec, VersionTarget};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("failed to invoke git: {0}")]
    Spawn(#[from] std::io::Error),

    #[error("git command failed ({args}): {stderr}")]
    CommandFailed { args: String, stderr: String },

    #[error("checkout at {} has uncommitted or untracked changes", path.display())]
    DirtyWorkingTree { path: PathBuf },

    #[error("no tag matching semver requirement '{req}' in {}", path.display())]
    NoMatchingTag { path: PathBuf, req: String },

    #[error("branch 'origin/{branch}' not found in {}", path.display())]
    MissingBranch { path: PathBuf, branch: String },

    #[error("invalid branch name '{branch}': {reason}")]
    InvalidBranch { branch: String, reason: String },
}

pub fn compute_build_cmd_hash(cmd: Option<&str>) -> String {
    match cmd {
        Some(c) if !c.trim().is_empty() => {
            let mut hasher = Sha256::new();
            hasher.update(c.trim().as_bytes());
            format!("sha256:{}", hex::encode(hasher.finalize()))
        }
        _ => String::new(),
    }
}

pub fn compute_tree_hash(dir: &Path) -> Result<String, std::io::Error> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();

    let mut hasher = Sha256::new();
    for rel in files {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        let bytes = fs::read(dir.join(&rel))?;
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Hash only Git-tracked files under `repo` (or `repo/subdir`), so untracked or
/// gitignored build outputs such as `node_modules/` do not trigger lockfile drift.
pub fn compute_git_tree_hash(repo: &Path, subdir: Option<&str>) -> Result<String, GitError> {
    let mut args = vec!["ls-files", "-z"];
    let clean_subdir = subdir
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty());
    if let Some(sub) = clean_subdir {
        args.push("--");
        args.push(sub);
    }

    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(repo)
        .args(&args)
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let prefix = clean_subdir.map(|s| format!("{s}/"));
    let root = match clean_subdir {
        Some(sub) => repo.join(sub),
        None => repo.to_path_buf(),
    };

    let mut files = Vec::new();
    for chunk in output.stdout.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let raw = String::from_utf8_lossy(chunk).into_owned();
        let rel = match &prefix {
            Some(p) => raw.strip_prefix(p).unwrap_or(&raw).to_string(),
            None => raw,
        };
        files.push(rel);
    }
    files.sort();

    let mut hasher = Sha256::new();
    for rel in files {
        let full_path = root.join(&rel);
        let bytes = fs::read(&full_path).map_err(|e| GitError::CommandFailed {
            args: format!("read {}", full_path.display()),
            stderr: e.to_string(),
        })?;
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn collect_files(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let normalized = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push(normalized);
            }
        }
    }
    Ok(())
}

pub struct GitRunner;

impl GitRunner {
    fn run(cwd: Option<&Path>, args: &[&str]) -> Result<String, GitError> {
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.args(args);
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(GitError::CommandFailed {
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub fn clone(url: &str, dest: &Path) -> Result<(), GitError> {
        let dest_str = dest.to_string_lossy();
        Self::run(
            None,
            &["clone", "--filter=blob:none", "--quiet", url, &dest_str],
        )?;
        Ok(())
    }

    pub fn fetch(repo: &Path) -> Result<(), GitError> {
        // Prune deleted remote branches so a stale tracking ref never satisfies a
        // branch target after the branch has been removed upstream.
        Self::run(
            Some(repo),
            &["fetch", "--prune", "--tags", "--quiet", "origin"],
        )?;
        Ok(())
    }

    pub fn checkout(repo: &Path, target: &str) -> Result<(), GitError> {
        if Self::is_dirty(repo)? {
            return Err(GitError::DirtyWorkingTree {
                path: repo.to_path_buf(),
            });
        }
        Self::run(Some(repo), &["checkout", "--quiet", target])?;
        Ok(())
    }

    pub fn rev_parse_head(repo: &Path) -> Result<String, GitError> {
        Self::run(Some(repo), &["rev-parse", "HEAD"])
    }

    pub fn rev_parse(repo: &Path, target: &str) -> Result<String, GitError> {
        Self::run(Some(repo), &["rev-parse", &format!("{target}^{{commit}}")])
    }

    pub fn show_file_optional(
        repo: &Path,
        rev: &str,
        rel_path: &str,
    ) -> Result<Option<String>, GitError> {
        let spec = format!("{rev}:{rel_path}");
        let output = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(repo)
            .args(["show", &spec])
            .output()?;
        if output.status.success() {
            return Ok(Some(
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.contains("exists on disk, but not in")
            || stderr.contains("does not exist in")
            || stderr.contains("path ") && stderr.contains("does not exist")
        {
            return Ok(None);
        }
        Err(GitError::CommandFailed {
            args: format!("show {spec}"),
            stderr,
        })
    }

    pub fn is_dirty(repo: &Path) -> Result<bool, GitError> {
        let out = Self::run(Some(repo), &["status", "--porcelain"])?;
        Ok(!out.is_empty())
    }

    pub fn list_tags(repo: &Path) -> Result<Vec<String>, GitError> {
        let out = Self::run(Some(repo), &["tag", "-l"])?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn resolve_semver_tag(
        repo: &Path,
        req: &semver::VersionReq,
    ) -> Result<Option<(String, semver::Version)>, GitError> {
        let tags = Self::list_tags(repo)?;
        let mut best: Option<(String, semver::Version)> = None;
        for tag in tags {
            let candidate = tag.strip_prefix('v').unwrap_or(&tag);
            if let Ok(ver) = semver::Version::parse(candidate) {
                if req.matches(&ver) {
                    let replace = match &best {
                        Some((_, cur)) => ver > *cur,
                        None => true,
                    };
                    if replace {
                        best = Some((tag, ver));
                    }
                }
            }
        }
        Ok(best)
    }

    fn ref_exists(repo: &Path, full_ref: &str) -> bool {
        Self::run(Some(repo), &["rev-parse", "--verify", "--quiet", full_ref]).is_ok()
    }

    pub fn default_remote_ref(repo: &Path) -> String {
        if let Ok(sym) = Self::run(
            Some(repo),
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        ) {
            if !sym.is_empty() {
                return sym;
            }
        }
        for candidate in ["refs/remotes/origin/main", "refs/remotes/origin/master"] {
            if Self::ref_exists(repo, candidate) {
                return candidate
                    .strip_prefix("refs/remotes/")
                    .unwrap_or(candidate)
                    .to_string();
            }
        }
        "HEAD".to_string()
    }

    pub fn default_target_label(repo: &Path) -> String {
        let default_ref = Self::default_remote_ref(repo);
        default_ref
            .strip_prefix("origin/")
            .unwrap_or(&default_ref)
            .to_string()
    }

    pub fn resolve_target(
        repo: &Path,
        target: &VersionTarget,
    ) -> Result<(String, String), GitError> {
        match target {
            VersionTarget::Version(VersionSpec::Semver(req)) => {
                let Some((tag, ver)) = Self::resolve_semver_tag(repo, req)? else {
                    return Err(GitError::NoMatchingTag {
                        path: repo.to_path_buf(),
                        req: req.to_string(),
                    });
                };
                Ok((tag, ver.to_string()))
            }
            VersionTarget::Version(VersionSpec::Ref(r)) => {
                // Preserve the old `version = "stable"` convention: prefer the
                // remote branch, otherwise fall back to a tag/ref of the same name.
                let remote_ref = format!("refs/remotes/origin/{r}");
                if Self::ref_exists(repo, &remote_ref) {
                    Ok((remote_ref, r.clone()))
                } else {
                    Ok((r.clone(), r.clone()))
                }
            }
            VersionTarget::Branch(branch) => {
                validate_branch_name(branch).map_err(|err| GitError::InvalidBranch {
                    branch: branch.clone(),
                    reason: err.to_string(),
                })?;
                // Authoritative Git ref-format check; no repo state is needed.
                Self::run(None, &["check-ref-format", &format!("refs/heads/{branch}")]).map_err(
                    |err| GitError::InvalidBranch {
                        branch: branch.clone(),
                        reason: err.to_string(),
                    },
                )?;
                let remote_ref = format!("refs/remotes/origin/{branch}");
                if !Self::ref_exists(repo, &remote_ref) {
                    return Err(GitError::MissingBranch {
                        path: repo.to_path_buf(),
                        branch: branch.clone(),
                    });
                }
                Ok((remote_ref, branch.clone()))
            }
            VersionTarget::Default => {
                let default_ref = Self::default_remote_ref(repo);
                let label = default_ref
                    .strip_prefix("origin/")
                    .unwrap_or(&default_ref)
                    .to_string();
                Ok((default_ref, label))
            }
        }
    }

    pub fn commit_summary(repo: &Path, from: &str, to: &str) -> Vec<String> {
        if from.is_empty() || from == to {
            return Vec::new();
        }
        let range = format!("{from}..{to}");
        Self::run(Some(repo), &["log", "--oneline", "--max-count=10", &range])
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

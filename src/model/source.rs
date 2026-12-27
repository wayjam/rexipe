use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SourceError {
    #[error("invalid plugin id '{0}': must start with ASCII lowercase alphanumeric and contain only [a-z0-9._-]")]
    InvalidPluginId(String),

    #[error("invalid source '{0}': expected github:<owner>/<repo>[@subdir], git:<url>[@subdir], or path:<dir>")]
    InvalidSourceFormat(String),

    #[error("invalid subdir '{0}': must be a clean relative path without '..' or root components")]
    InvalidSubdir(String),

    #[error("empty version specifier")]
    EmptyVersion,

    #[error("invalid branch name '{0}': must be a valid Git branch name")]
    InvalidBranch(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(String);

impl PluginId {
    pub fn new(raw: impl Into<String>) -> Result<Self, SourceError> {
        let s = raw.into();
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Err(SourceError::InvalidPluginId(s));
        }
        let first = bytes[0];
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(SourceError::InvalidPluginId(s));
        }
        if !bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        }) {
            return Err(SourceError::InvalidPluginId(s));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PluginId {
    type Err = SourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for PluginId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PluginId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        PluginId::new(s).map_err(serde::de::Error::custom)
    }
}

fn validate_subdir(raw: &str) -> Result<String, SourceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SourceError::InvalidSubdir(raw.to_string()));
    }
    let path = Path::new(trimmed);
    let mut clean_parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean_parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SourceError::InvalidSubdir(raw.to_string()));
            }
        }
    }
    if clean_parts.is_empty() {
        return Err(SourceError::InvalidSubdir(raw.to_string()));
    }
    Ok(clean_parts.join("/"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    GitHub {
        owner: String,
        repo: String,
        subdir: Option<String>,
    },
    Git {
        url: String,
        subdir: Option<String>,
    },
    Path {
        dir: PathBuf,
    },
}

impl PluginSource {
    pub fn clone_url(&self) -> Option<String> {
        match self {
            PluginSource::GitHub { owner, repo, .. } => {
                Some(format!("https://github.com/{owner}/{repo}.git"))
            }
            PluginSource::Git { url, .. } => Some(url.clone()),
            PluginSource::Path { .. } => None,
        }
    }

    pub fn subdir(&self) -> Option<&str> {
        match self {
            PluginSource::GitHub { subdir, .. } | PluginSource::Git { subdir, .. } => {
                subdir.as_deref()
            }
            PluginSource::Path { .. } => None,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, PluginSource::Path { .. })
    }

    pub fn canonical_string(&self) -> String {
        match self {
            PluginSource::GitHub {
                owner,
                repo,
                subdir,
            } => match subdir {
                Some(sub) => format!("github:{owner}/{repo}@{sub}"),
                None => format!("github:{owner}/{repo}"),
            },
            PluginSource::Git { url, subdir } => match subdir {
                Some(sub) => format!("git:{url}@{sub}"),
                None => format!("git:{url}"),
            },
            PluginSource::Path { dir } => format!("path:{}", dir.display()),
        }
    }

    pub fn infer_plugin_id(&self) -> Result<PluginId, SourceError> {
        let candidate = match self {
            PluginSource::GitHub { repo, subdir, .. } => {
                if let Some(sub) = subdir {
                    sub.rsplit('/').next().unwrap_or(repo)
                } else {
                    repo.as_str()
                }
            }
            PluginSource::Git { url, subdir } => {
                if let Some(sub) = subdir {
                    sub.rsplit('/').next().unwrap_or("plugin")
                } else {
                    url.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or("plugin")
                        .trim_end_matches(".git")
                }
            }
            PluginSource::Path { dir } => dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("local-plugin"),
        };

        let normalized: String = candidate
            .trim_end_matches(".rex")
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .collect();

        PluginId::new(normalized)
    }
}

impl FromStr for PluginSource {
    type Err = SourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if let Some(rest) = trimmed.strip_prefix("github:") {
            let (repo_part, subdir) = match rest.split_once('@') {
                Some((r, sub)) => (r, Some(validate_subdir(sub)?)),
                None => (rest, None),
            };
            let mut parts = repo_part.split('/');
            let owner = parts.next().unwrap_or("");
            let repo = parts.next().unwrap_or("");
            if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
                return Err(SourceError::InvalidSourceFormat(s.to_string()));
            }
            Ok(PluginSource::GitHub {
                owner: owner.to_string(),
                repo: repo.to_string(),
                subdir,
            })
        } else if let Some(rest) = trimmed.strip_prefix("git:") {
            if rest.is_empty() {
                return Err(SourceError::InvalidSourceFormat(s.to_string()));
            }
            let (url, subdir) = split_git_url_and_subdir(rest)?;
            if url.is_empty() {
                return Err(SourceError::InvalidSourceFormat(s.to_string()));
            }
            Ok(PluginSource::Git {
                url: url.to_string(),
                subdir,
            })
        } else if let Some(rest) = trimmed.strip_prefix("path:") {
            let clean = rest.trim();
            if clean.is_empty() {
                return Err(SourceError::InvalidSourceFormat(s.to_string()));
            }
            Ok(PluginSource::Path {
                dir: PathBuf::from(clean),
            })
        } else {
            Err(SourceError::InvalidSourceFormat(s.to_string()))
        }
    }
}

fn split_git_url_and_subdir(rest: &str) -> Result<(&str, Option<String>), SourceError> {
    if let Some(idx) = rest.rfind('@') {
        let before = &rest[..idx];
        let after = &rest[idx + 1..];
        let is_ssh_user = !before.contains("://") && after.contains(':');
        if !is_ssh_user {
            return Ok((before, Some(validate_subdir(after)?)));
        }
    }
    Ok((rest, None))
}

impl fmt::Display for PluginSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

impl Serialize for PluginSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical_string())
    }
}

impl<'de> Deserialize<'de> for PluginSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        PluginSource::from_str(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSpec {
    Semver(semver::VersionReq),
    Ref(String),
}

/// Strict Git branch name validation matching `git check-ref-format refs/heads/<name>`
/// plus the branch-name restrictions that reject leading '-' and reserved names.
pub fn validate_branch_name(raw: &str) -> Result<String, SourceError> {
    if raw.is_empty()
        || raw != raw.trim()
        || raw == "@"
        || raw == "HEAD"
        || raw.starts_with('-')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.ends_with('.')
        || raw.contains("..")
        || raw.contains("//")
        || raw.contains("@{")
    {
        return Err(SourceError::InvalidBranch(raw.to_string()));
    }
    for byte in raw.bytes() {
        if byte < 0x20
            || byte == 0x7f
            || matches!(byte, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        {
            return Err(SourceError::InvalidBranch(raw.to_string()));
        }
    }
    for component in raw.split('/') {
        if component.is_empty() || component.starts_with('.') || component.ends_with(".lock") {
            return Err(SourceError::InvalidBranch(raw.to_string()));
        }
    }
    Ok(raw.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionTarget {
    Default,
    Version(VersionSpec),
    Branch(String),
}

impl VersionTarget {
    pub fn from_fields(
        version: Option<&VersionSpec>,
        branch: Option<&str>,
    ) -> Result<Self, SourceError> {
        match (version, branch) {
            (Some(_), Some(_)) => Err(SourceError::InvalidBranch(
                "version and branch are mutually exclusive".to_string(),
            )),
            (Some(version), None) => Ok(VersionTarget::Version(version.clone())),
            (None, Some(branch)) => Ok(VersionTarget::Branch(validate_branch_name(branch)?)),
            (None, None) => Ok(VersionTarget::Default),
        }
    }
}

impl fmt::Display for VersionTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionTarget::Default => f.write_str("default"),
            VersionTarget::Version(version) => write!(f, "version:{version}"),
            VersionTarget::Branch(branch) => write!(f, "branch:{branch}"),
        }
    }
}

impl FromStr for VersionTarget {
    type Err = SourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "default" {
            return Ok(VersionTarget::Default);
        }
        if let Some(rest) = s.strip_prefix("version:") {
            return Ok(VersionTarget::Version(VersionSpec::parse(rest)?));
        }
        if let Some(rest) = s.strip_prefix("branch:") {
            return Ok(VersionTarget::Branch(validate_branch_name(rest)?));
        }
        Err(SourceError::InvalidBranch(s.to_string()))
    }
}

impl Serialize for VersionTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VersionTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        VersionTarget::from_str(&s).map_err(serde::de::Error::custom)
    }
}

fn semver_reqs_compatible(combined: &semver::VersionReq) -> bool {
    let mut candidates = vec![
        semver::Version::new(0, 0, 0),
        semver::Version::new(0, 0, 1),
        semver::Version::new(0, 1, 0),
        semver::Version::new(1, 0, 0),
    ];
    for comp in &combined.comparators {
        let major = comp.major;
        let minor = comp.minor.unwrap_or(0);
        let patch = comp.patch.unwrap_or(0);
        candidates.push(semver::Version::new(major, minor, patch));
        if let Some(p) = patch.checked_add(1) {
            candidates.push(semver::Version::new(major, minor, p));
        }
        if let Some(m) = minor.checked_add(1) {
            candidates.push(semver::Version::new(major, m, 0));
        }
        if let Some(maj) = major.checked_add(1) {
            candidates.push(semver::Version::new(maj, 0, 0));
        }
    }
    candidates.iter().any(|v| combined.matches(v))
}

impl VersionSpec {
    pub fn parse(raw: &str) -> Result<Self, SourceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SourceError::EmptyVersion);
        }
        let looks_like_semver = trimmed.starts_with('^')
            || trimmed.starts_with('~')
            || trimmed.starts_with('>')
            || trimmed.starts_with('<')
            || trimmed.starts_with('=');
        if looks_like_semver {
            if let Ok(req) = semver::VersionReq::parse(trimmed) {
                return Ok(VersionSpec::Semver(req));
            }
        }
        Ok(VersionSpec::Ref(trimmed.to_string()))
    }

    pub fn combine(&self, other: &VersionSpec) -> Result<VersionSpec, String> {
        match (self, other) {
            (VersionSpec::Ref(a), VersionSpec::Ref(b)) => {
                if a == b {
                    Ok(VersionSpec::Ref(a.clone()))
                } else {
                    Err(format!("incompatible refs '{a}' vs '{b}'"))
                }
            }
            (VersionSpec::Semver(a), VersionSpec::Semver(b)) => {
                let mut comparators = a.comparators.clone();
                for comp in &b.comparators {
                    if !comparators.contains(comp) {
                        comparators.push(comp.clone());
                    }
                }
                let combined = semver::VersionReq { comparators };
                if !semver_reqs_compatible(&combined) {
                    return Err(format!("incompatible semver constraints '{a}' vs '{b}'"));
                }
                Ok(VersionSpec::Semver(combined))
            }
            (VersionSpec::Ref(r), VersionSpec::Semver(req))
            | (VersionSpec::Semver(req), VersionSpec::Ref(r)) => {
                let candidate = r.strip_prefix('v').unwrap_or(r);
                if let Ok(ver) = semver::Version::parse(candidate) {
                    if req.matches(&ver) {
                        return Ok(VersionSpec::Ref(r.clone()));
                    }
                    return Err(format!("version '{r}' does not satisfy '{req}'"));
                }
                Err(format!("incompatible version constraints '{r}' vs '{req}'"))
            }
        }
    }

    pub fn matches_resolved_version(&self, resolved_version: &str) -> Result<bool, String> {
        let trimmed = resolved_version.trim();
        if trimmed.is_empty() {
            return Ok(true);
        }
        match self {
            VersionSpec::Ref(r) => {
                Ok(r == trimmed || r.strip_prefix('v') == trimmed.strip_prefix('v'))
            }
            VersionSpec::Semver(req) => {
                let candidate = trimmed.strip_prefix('v').unwrap_or(trimmed);
                let Ok(ver) = semver::Version::parse(candidate) else {
                    return Ok(false);
                };
                Ok(req.matches(&ver))
            }
        }
    }
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionSpec::Semver(req) => write!(f, "{req}"),
            VersionSpec::Ref(r) => f.write_str(r),
        }
    }
}

impl Serialize for VersionSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VersionSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        VersionSpec::parse(&s).map_err(serde::de::Error::custom)
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(stripped) = path.strip_prefix("~") {
        if let Some(home) = home_dir() {
            return home.join(stripped);
        }
    }
    path.to_path_buf()
}

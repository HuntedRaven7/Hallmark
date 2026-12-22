//! Detection of Git and jj repositories, linked worktrees, bare repositories and
//! missing CLI binaries with actionable messages.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use hallmark_core::{CapabilitySet, VcsCapabilities, VcsCapability, VcsKind, require_vcs};

use crate::error::{GitError, Result};
use crate::paths::slash_string;

/// Availability of the external VCS binaries on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryStatus {
    pub git: Option<PathBuf>,
    pub jj: Option<PathBuf>,
}

impl BinaryStatus {
    /// Probe `PATH` for `git` and `jj`.
    #[must_use]
    pub fn probe() -> Self {
        Self {
            git: find_binary("git"),
            jj: find_binary("jj"),
        }
    }

    #[must_use]
    pub fn has_git(&self) -> bool {
        self.git.is_some()
    }

    #[must_use]
    pub fn has_jj(&self) -> bool {
        self.jj.is_some()
    }

    /// Produce a human-readable message describing missing binaries, or `None` when both exist.
    #[must_use]
    pub fn missing_message(&self) -> Option<String> {
        let mut missing = Vec::new();
        if self.git.is_none() {
            missing.push("`git` (install Git)");
        }
        if self.jj.is_none() {
            missing.push("`jj` (install Jujutsu to open jj repositories)");
        }
        if missing.is_empty() {
            None
        } else {
            Some(format!(
                "missing VCS binaries on PATH: {}",
                missing.join("; ")
            ))
        }
    }
}

/// Look up an executable on `PATH`, respecting `PATHEXT` on Windows.
#[must_use]
pub fn find_binary(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        if name.contains(std::path::MAIN_SEPARATOR) {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
            continue;
        }
        #[cfg(windows)]
        let extensions: Vec<String> = std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(|ext| ext.to_ascii_lowercase())
            .collect();
        #[cfg(windows)]
        let candidates = {
            let mut list = Vec::new();
            let lower = name.to_ascii_lowercase();
            for ext in &extensions {
                if lower.ends_with(ext) {
                    list.push(dir.join(name));
                }
                list.push(dir.join(format!("{name}{ext}")));
            }
            list
        };
        #[cfg(not(windows))]
        let candidates = [dir.join(name)];

        for candidate in candidates {
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && path
                .metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Ensure the `git` binary is available, returning a clear error otherwise.
pub fn ensure_git() -> Result<PathBuf> {
    find_binary("git").ok_or(GitError::GitBinaryMissing)
}

/// Construct the actionable error returned when a VCS CLI is absent.
#[must_use]
pub fn missing_vcs_binary_error(kind: VcsKind, path: &Path) -> GitError {
    let binary = match kind {
        VcsKind::Git => "git",
        VcsKind::Jj => "jj",
    };
    GitError::VcsBinaryMissing {
        kind,
        path: slash_string(path),
        binary,
    }
}

/// Ensure the CLI for `kind` is available for a repository at `path`.
pub fn ensure_vcs_binary(kind: VcsKind, path: &Path) -> Result<PathBuf> {
    match kind {
        VcsKind::Git => ensure_git(),
        VcsKind::Jj => find_binary("jj").ok_or_else(|| missing_vcs_binary_error(kind, path)),
    }
}

/// Capability profile advertised by the Git backend.
#[must_use]
pub fn git_capabilities() -> CapabilitySet {
    CapabilitySet::vcs(VcsCapabilities::git())
}

/// Guard capability-dependent operations with the shared domain checks.
pub fn require_git_capability(cap: VcsCapability) -> Result<()> {
    require_vcs("git", git_capabilities(), &[cap]).map_err(GitError::from)
}

/// Detected repository on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VcsDetection {
    /// Which VCS owns this directory.
    pub kind: VcsKind,
    /// Root of the repository (working tree for non-bare Git, `.jj` root for jj).
    pub root: PathBuf,
    /// Canonical Git directory (`<root>/.git` or the resolved `gitdir:` target).
    pub git_dir: Option<PathBuf>,
    /// True when a jj repo is colocated with a Git repo.
    pub colocated: bool,
    /// True for a bare Git repository (no working tree).
    pub bare: bool,
    /// True when `<root>/.git` is a file pointing at a linked worktree git dir.
    pub linked_worktree: bool,
    /// Root of an enclosing `.jj` directory, when present.
    pub jj_root: Option<PathBuf>,
}

impl VcsDetection {
    /// Check that the required CLI is installed for this detected repository.
    pub fn ensure_binary(&self) -> Result<PathBuf> {
        ensure_vcs_binary(self.kind, &self.root)
    }
}

/// Detect a Git or jj repository at or above `path`, without creating anything.
///
/// A `.jj` directory takes precedence (jj may be colocated with Git). Bare Git
/// repositories and linked worktrees are recognized too.
pub fn detect_vcs(path: &Path) -> Result<Option<VcsDetection>> {
    let start = crate::paths::canonical(path);
    let mut current: Option<&Path> = Some(start.as_path());
    let mut jj_root: Option<PathBuf> = None;
    let mut git_detection: Option<VcsDetection> = None;

    while let Some(dir) = current {
        if jj_root.is_none() && dir.join(".jj").is_dir() {
            jj_root = Some(dir.to_path_buf());
        }
        if git_detection.is_none() {
            git_detection = detect_git_at(dir);
        }
        if jj_root.is_some() && git_detection.is_some() {
            break;
        }
        current = dir.parent();
    }

    if let Some(jj) = jj_root {
        let colocated = git_detection.is_some();
        return Ok(Some(VcsDetection {
            kind: VcsKind::Jj,
            root: jj.clone(),
            git_dir: git_detection.as_ref().and_then(|d| d.git_dir.clone()),
            colocated,
            bare: false,
            linked_worktree: false,
            jj_root: Some(jj),
        }));
    }
    Ok(git_detection)
}

/// Detect a Git repository at or above `path`, ignoring jj-only repositories.
pub fn detect_git(path: &Path) -> Result<Option<VcsDetection>> {
    let start = crate::paths::canonical(path);
    let mut current: Option<&Path> = Some(start.as_path());
    while let Some(dir) = current {
        if let Some(detection) = detect_git_at(dir) {
            return Ok(Some(detection));
        }
        current = dir.parent();
    }
    Ok(None)
}

fn detect_git_at(dir: &Path) -> Option<VcsDetection> {
    let dot_git = dir.join(".git");
    let has_dot_git = dot_git.is_dir() || dot_git.is_file();
    let is_bare_marker =
        dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir();
    if !has_dot_git && !is_bare_marker {
        return None;
    }
    let repo = gix::open(dir).ok()?;
    let git_dir = repo.git_dir().to_path_buf();
    let bare = repo.workdir().is_none();
    let linked_worktree = dot_git.is_file();
    Some(VcsDetection {
        kind: VcsKind::Git,
        root: dir.to_path_buf(),
        git_dir: Some(git_dir),
        colocated: false,
        bare,
        linked_worktree,
        jj_root: None,
    })
}

/// Resolve `gitdir: <path>` from a linked worktree's `.git` file.
pub fn read_linked_git_dir(worktree_root: &Path) -> Result<Option<PathBuf>> {
    let dot_git = worktree_root.join(".git");
    if !dot_git.is_file() {
        return Ok(None);
    }
    let content = fs::read_to_string(&dot_git)?;
    let Some(target) = content.trim().strip_prefix("gitdir:") else {
        return Err(GitError::backend(format!(
            "invalid linked worktree gitdir file: {}",
            dot_git.display()
        )));
    };
    let target = Path::new(target.trim());
    Ok(Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        worktree_root.join(target)
    }))
}

/// Detect the forge hosting a remote URL, if recognized.
#[must_use]
pub fn forge_from_url(url: &str) -> Option<hallmark_core::ForgeKind> {
    use hallmark_core::ForgeKind;
    let lower = url.to_ascii_lowercase();
    if lower.contains("github.com") {
        Some(ForgeKind::GitHub)
    } else if lower.contains("gitlab.com") || lower.contains("gitlab.") {
        Some(ForgeKind::GitLab)
    } else if lower.contains("codeberg.org") || lower.contains("forgejo") {
        Some(ForgeKind::Forgejo)
    } else if lower.contains("gitea") {
        Some(ForgeKind::Gitea)
    } else {
        None
    }
}

/// Environment variable name used by Git to select a credential helper.
pub const CREDENTIAL_HELPER_CONFIG: &str = "credential.helper";

/// Convenience helper returning whether `path` looks like a jj repository directory.
#[must_use]
pub fn is_jj_repo(path: &Path) -> bool {
    path.join(".jj").is_dir()
}

/// Check that `name` is a safe single git ref/remote/branch component.
pub fn safe_name(name: &str) -> Result<&str> {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("..")
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(|c| {
            c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '@' | '{')
        })
    {
        return Err(GitError::backend(format!("invalid git name: {name}")));
    }
    Ok(name)
}

/// Convert an `OsStr` to a UTF-8 string for domain types, or return a clear error.
pub fn utf8_os(os: &OsStr) -> Result<&str> {
    os.to_str()
        .ok_or_else(|| GitError::backend(format!("non-UTF-8 path: {}", os.to_string_lossy())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_test::git::GitFixture;

    #[test]
    fn forge_from_url_detects_known_hosts() {
        assert_eq!(
            forge_from_url("git@github.com:a/b.git"),
            Some(hallmark_core::ForgeKind::GitHub)
        );
        assert_eq!(
            forge_from_url("https://codeberg.org/a/b"),
            Some(hallmark_core::ForgeKind::Forgejo)
        );
        assert_eq!(forge_from_url("https://example.com/a/b"), None);
    }

    #[test]
    fn detects_git_repo_and_nested_paths() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("work").expect("init");
        repo.write_text("README.md", "hello\n").expect("write");
        repo.commit_all("initial").expect("commit");

        let found = detect_git(&repo.path().join("README.md"))
            .expect("detect")
            .expect("git detection");
        assert_eq!(found.kind, VcsKind::Git);
        assert!(!found.bare);
        assert!(!found.linked_worktree);
        assert_eq!(found.root, crate::paths::canonical(repo.path()));
    }

    #[test]
    fn detects_bare_repo() {
        let fixture = GitFixture::new().expect("fixture");
        let bare = fixture.bare_remote("remote.git").expect("bare");
        let found = detect_git(&bare).expect("detect").expect("detection");
        assert!(found.bare);
        assert_eq!(found.root, crate::paths::canonical(&bare));
    }

    #[test]
    fn detects_jj_and_colocated_repo() {
        let fixture = GitFixture::new().expect("fixture");
        let repo = fixture.init("colocated").expect("init");
        fs::create_dir(repo.path().join(".jj")).expect("create .jj");

        let found = detect_vcs(repo.path()).expect("detect").expect("detection");
        assert_eq!(found.kind, VcsKind::Jj);
        assert!(found.colocated);
        assert!(found.git_dir.is_some());
    }

    #[test]
    fn missing_jj_binary_error_is_actionable() {
        let msg = missing_vcs_binary_error(VcsKind::Jj, Path::new("/tmp/example")).to_string();
        assert!(msg.contains("jj"), "unexpected message: {msg}");
        assert!(msg.contains("PATH"), "unexpected message: {msg}");
        // jj is installed on CI, so either the binary resolves or the same clear error is returned.
        if let Err(err) = ensure_vcs_binary(VcsKind::Jj, Path::new("/tmp/example")) {
            assert_eq!(err.to_string(), msg);
        }
    }

    #[test]
    fn safe_name_rejects_unsafe_refs() {
        assert_eq!(safe_name("feature/x").unwrap(), "feature/x");
        assert!(safe_name("-bad").is_err());
        assert!(safe_name("a..b").is_err());
        assert!(safe_name("a b").is_err());
    }
}

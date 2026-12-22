//! Fast in-process Git reads for colocated jj repositories, with a `jj` CLI fallback.
//!
//! In a colocated repo, `gix` reads `.git/config` and `.git/HEAD` without spawning
//! a child process. Non-colocated jj repos use `jj git remote list` instead.

use gix::bstr::ByteSlice;
use hallmark_core::{ForgeKind, RefName, Remote};

use crate::cli::JjCli;

/// Git metadata read from a colocated repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColocatedInfo {
    pub remotes: Vec<Remote>,
    pub head: Option<RefName>,
}

/// Read remotes and HEAD via `gix` when `root/.git` is present.
#[must_use]
pub fn read_gix(root: &std::path::Path) -> Option<ColocatedInfo> {
    if !root.join(".git").exists() {
        return None;
    }
    let repo = gix::open_opts(root, gix::open::Options::isolated()).ok()?;
    let remotes = repo
        .remote_names()
        .into_iter()
        .filter_map(|name| {
            let name = String::from_utf8_lossy(name.as_slice()).into_owned();
            let url = repo
                .config
                .resolved
                .string_by("remote", name.as_str(), "url")
                .map(|url| String::from_utf8_lossy(url.as_slice()).into_owned())?;
            Some(Remote {
                name,
                forge: infer_forge(&url),
                url,
            })
        })
        .collect();
    let head = repo.head().ok().and_then(|head| {
        head.referent_name()
            .map(|name| RefName::new(name.as_bstr().to_string()))
    });
    Some(ColocatedInfo { remotes, head })
}

/// Read remotes via `jj git remote list` for non-colocated repositories.
pub fn read_remotes_via_jj(cli: &JjCli, root: &std::path::Path) -> Vec<Remote> {
    let Ok(stdout) = cli.output(root, &["git", "remote", "list"]) else {
        return Vec::new();
    };
    stdout
        .lines()
        .filter_map(|line| {
            let (name, url) = line.trim().split_once(' ')?;
            if name.is_empty() || url.is_empty() {
                return None;
            }
            Some(Remote {
                name: name.to_owned(),
                forge: infer_forge(url),
                url: url.to_owned(),
            })
        })
        .collect()
}

/// Best-effort forge inference from a remote URL.
#[must_use]
pub fn infer_forge(url: &str) -> Option<ForgeKind> {
    let lower = url.to_ascii_lowercase();
    if lower.contains("github.com") {
        Some(ForgeKind::GitHub)
    } else if lower.contains("gitlab.com") {
        Some(ForgeKind::GitLab)
    } else if lower.contains("codeberg.org") {
        Some(ForgeKind::Forgejo)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_known_forges_and_ignores_unknown() {
        assert_eq!(
            infer_forge("git@github.com:HuntedRaven7/Hallmark.git"),
            Some(ForgeKind::GitHub)
        );
        assert_eq!(
            infer_forge("https://gitlab.com/group/repo.git"),
            Some(ForgeKind::GitLab)
        );
        assert_eq!(
            infer_forge("https://codeberg.org/user/repo.git"),
            Some(ForgeKind::Forgejo)
        );
        assert_eq!(infer_forge("https://example.invalid/repo.git"), None);
    }
}

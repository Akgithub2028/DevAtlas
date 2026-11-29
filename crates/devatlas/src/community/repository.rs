use super::{store, tools};
use crate::{catalog::Root, git, linux};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revision {
    pub common_id: String,
    pub worktree: String,
    pub oid: String,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
}

pub(super) struct Repository {
    pub worktree: PathBuf,
    pub git_dir: PathBuf,
    common_dir: PathBuf,
    relative: String,
    common_id: String,
}

impl Repository {
    pub fn find(root: &Root, cwd: &str) -> io::Result<Self> {
        let cwd = if cwd == "." {
            Path::new("")
        } else {
            Path::new(cwd)
        };
        for relative in cwd.ancestors() {
            let Some((git_dir, common_dir, identity)) = git::approved_metadata(root, relative)
            else {
                continue;
            };
            let relative = relative
                .to_str()
                .ok_or_else(|| store::error("invalid worktree path"))?;
            return Ok(Self {
                worktree: root.path.join(relative),
                git_dir,
                common_dir,
                relative: if relative.is_empty() {
                    ".".into()
                } else {
                    relative.into()
                },
                common_id: identity,
            });
        }
        Err(store::error("no approved Git worktree"))
    }

    pub fn command(&self) -> Command {
        let mut git = Command::new("/usr/bin/git");
        git.current_dir(&self.worktree)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_COMMON_DIR", &self.common_dir)
            .env("GIT_WORK_TREE", &self.worktree)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "protocol.allow=never",
            ]);
        git
    }

    pub fn config_safe(&self) -> io::Result<()> {
        // Reject configurations that introduce another config file, external filters,
        // alternate worktree metadata, or partial-clone fetch behavior.
        let common = linux::open_root(&self.common_dir)?;
        let primary = linux::open_root(&self.git_dir)?;
        if !linux::open_beneath(&common, Path::new("config"), false)?
            .metadata()?
            .is_file()
        {
            return Err(store::error("Git configuration is not a regular file"));
        }
        let mut cmd = self.command();
        let output = tools::bounded(
            cmd.args([
                "config",
                "--local",
                "--no-includes",
                "--null",
                "--name-only",
                "--list",
            ]),
            3,
            64 * 1024,
        )?;
        if !output.status.success() {
            return Err(store::error("Git configuration could not be reviewed"));
        }
        for key in output
            .bytes
            .split(|byte| *byte == 0)
            .filter(|key| !key.is_empty())
        {
            let key =
                std::str::from_utf8(key).map_err(|_| store::error("invalid Git configuration"))?;
            if key.starts_with("filter.")
                || key.starts_with("include")
                || key.starts_with("extensions.")
                || matches!(key, "core.worktree" | "core.fsmonitor" | "core.sshcommand")
                || key.ends_with(".promisor")
            {
                return Err(store::error("Git configuration requires separate review"));
            }
        }
        for (dir, path) in [
            (&common, "objects/info/alternates"),
            (&common, "objects/info/http-alternates"),
            (&primary, "config.worktree"),
        ] {
            match linux::open_beneath(dir, Path::new(path), false) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(store::error("unsupported Git metadata configuration")),
            }
        }
        Ok(())
    }

    pub fn revision(&self) -> io::Result<Revision> {
        self.config_safe()?;
        let head = tools::bounded(
            self.command().args(["rev-parse", "--verify", "HEAD"]),
            3,
            256,
        )?;
        if !head.status.success() {
            return Err(store::error("Git HEAD is missing"));
        }
        let oid = std::str::from_utf8(&head.bytes).unwrap_or_default().trim();
        if !valid_oid(oid) {
            return Err(store::error("invalid Git revision"));
        }
        let branch = tools::bounded(
            self.command().args(["symbolic-ref", "--quiet", "HEAD"]),
            3,
            4096,
        )?;
        let branch = if branch.status.success() {
            let name = std::str::from_utf8(&branch.bytes)
                .unwrap_or_default()
                .trim();
            name.strip_prefix("refs/heads/")
                .filter(|name| !name.chars().any(char::is_control))
                .map(str::to_owned)
        } else {
            None
        };
        let status = tools::bounded(
            self.command().args([
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
                "--ignore-submodules=all",
            ]),
            5,
            1024 * 1024,
        );
        let dirty = status
            .ok()
            .filter(|output| output.status.success())
            .map(|output| !output.bytes.is_empty());
        Ok(Revision {
            common_id: self.common_id.clone(),
            worktree: self.relative.clone(),
            oid: oid.into(),
            branch,
            dirty,
        })
    }
}

pub(super) fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn require_commit(repository: &Repository, oid: &str) -> io::Result<()> {
    if !valid_oid(oid) {
        return Err(store::error("invalid saved Git object ID"));
    }
    let found = tools::bounded(repository.command().args(["cat-file", "-t", oid]), 3, 128)?;
    if !found.status.success() || found.bytes != b"commit\n" {
        return Err(store::error("saved commit is unavailable locally"));
    }
    Ok(())
}

pub(super) fn verify_commit(root: &Root, saved: &Revision) -> io::Result<()> {
    let repository = Repository::find(root, &saved.worktree)?;
    require_commit(&repository, &saved.oid)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Checkout {
    pub source: Revision,
    pub desired_oid: String,
    pub destination: String,
    pub parent_dev: u64,
    pub parent_ino: u64,
    pub reuse: bool,
}

pub(super) fn preflight(
    root: &Root,
    saved: &Revision,
    fresh: Option<&str>,
) -> io::Result<Checkout> {
    use std::os::unix::fs::MetadataExt;
    let dir = root.open()?;
    let repository = Repository::find(root, &saved.worktree)?;
    let current = repository.revision()?;
    if current.common_id != saved.common_id || current.worktree != saved.worktree {
        return Err(store::error("saved repository identity no longer matches"));
    }
    require_commit(&repository, &saved.oid)?;
    let (destination, parent, reuse) = if let Some(target) = fresh {
        store::allowed(&dir, target, true)?;
        if target == "." {
            return Err(store::error(
                "fresh worktree needs an unused path under the root",
            ));
        }
        let parent = target.rsplit_once('/').map_or(".", |(parent, _)| parent);
        let meta = store::file(&dir, parent, true)?.metadata()?;
        match std::fs::symlink_metadata(root.path.join(target)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(store::error("fresh worktree destination is occupied")),
        }
        (target.to_owned(), meta, false)
    } else {
        if current.oid != saved.oid
            || current.branch != saved.branch
            || current.dirty != Some(false)
        {
            return Err(store::error(
                "saved worktree is dirty, divergent, or on a different branch",
            ));
        }
        let meta = store::file(&dir, &current.worktree, true)?.metadata()?;
        (current.worktree.clone(), meta, true)
    };
    Ok(Checkout {
        source: current,
        desired_oid: saved.oid.clone(),
        destination,
        parent_dev: parent.dev(),
        parent_ino: parent.ino(),
        reuse,
    })
}

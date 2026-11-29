use crate::linux;
use std::{
    ffi::{c_char, CString, OsStr},
    fs::File,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const RULE_FILES: [&str; 2] = [".gitignore", ".devatlasignore"];
const RULE_BYTES: usize = 32 * 1024;

extern "C" {
    fn fnmatch(pattern: *const c_char, value: *const c_char, flags: i32) -> i32;
}

pub fn is_rule_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| RULE_FILES.iter().any(|r| name == *r))
}

pub fn protected(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".git"
            | ".hg"
            | ".svn"
            | ".ssh"
            | ".gnupg"
            | ".aws"
            | ".kube"
            | ".azure"
            | ".codex"
            | ".claude"
            | ".password-store"
            | ".docker"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".git-credentials"
            | ".envrc"
            | ".bash_history"
            | ".zsh_history"
            | "node_modules"
            | ".venv"
            | "__pycache__"
            | "target"
            | "dist"
            | ".cache"
            | "kubeconfig"
            | "credentials"
            | "credentials.json"
            | "secrets"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
    ) || name == ".env"
        || name.starts_with(".env.")
        || [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".kdbx",
            ".tfstate",
            ".tfstate.backup",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

struct Rule {
    base: PathBuf,
    parts: Vec<CString>,
    basename: bool,
    directory: bool,
    include: bool,
}

impl Rule {
    fn parse(base: &Path, mut line: &[u8]) -> Option<Self> {
        line = line.strip_suffix(b"\r").unwrap_or(line);
        while line.ends_with(b" ") && !line.ends_with(b"\\ ") {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() || line.starts_with(b"#") {
            return None;
        }
        let include = line.starts_with(b"!");
        if include {
            line = &line[1..];
        }
        let directory = line.ends_with(b"/");
        if directory {
            line = &line[..line.len() - 1];
        }
        let basename = !line.contains(&b'/');
        line = line.strip_prefix(b"/").unwrap_or(line);
        let parts: Vec<_> = line
            .split(|b| *b == b'/')
            .map(CString::new)
            .collect::<Result<_, _>>()
            .ok()?;
        if parts.is_empty() || parts.len() > 64 || parts.iter().any(|p| p.as_bytes().is_empty()) {
            return None;
        }
        Some(Self {
            base: base.to_path_buf(),
            parts,
            basename,
            directory,
            include,
        })
    }

    fn matches(&self, path: &Path, directory: bool) -> bool {
        if self.directory && !directory {
            return false;
        }
        let Ok(relative) = path.strip_prefix(&self.base) else {
            return false;
        };
        let compare = |pattern: &CString, value: &CString| unsafe {
            fnmatch(pattern.as_ptr(), value.as_ptr(), 0) == 0
        };
        if self.basename {
            return relative
                .file_name()
                .and_then(|name| CString::new(name.as_bytes()).ok())
                .is_some_and(|name| compare(&self.parts[0], &name));
        }
        let Ok(parts) = relative
            .iter()
            .map(|part| CString::new(part.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
        else {
            return false;
        };
        // A globstar can consume zero or more complete path components.
        let mut reachable = vec![false; parts.len() + 1];
        reachable[0] = true;
        for (index, pattern) in self.parts.iter().enumerate() {
            if pattern.as_bytes() == b"**" {
                if index + 1 == self.parts.len() && index > 0 {
                    for i in (1..reachable.len()).rev() {
                        reachable[i] = reachable[i - 1];
                    }
                    reachable[0] = false;
                }
                for i in 1..reachable.len() {
                    reachable[i] |= reachable[i - 1];
                }
            } else {
                for i in (1..reachable.len()).rev() {
                    reachable[i] = reachable[i - 1] && compare(pattern, &parts[i - 1]);
                }
                reachable[0] = false;
            }
        }
        reachable[parts.len()]
    }
}

#[derive(Default)]
pub struct Rules(Vec<Rule>);

impl Rules {
    pub fn descend(&mut self, dir: &File, relative: &Path) -> io::Result<usize> {
        let previous = self.0.len();
        for name in RULE_FILES {
            let file = match linux::open_beneath(dir, Path::new(name), false) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let bytes = linux::read_bounded(&file, RULE_BYTES)?;
            if bytes.len() > RULE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ignore file exceeds limit",
                ));
            }
            for line in bytes.split(|byte| *byte == b'\n') {
                if let Some(rule) = Rule::parse(relative, line) {
                    if self.0.len() >= 4096 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many ignore rules",
                        ));
                    }
                    self.0.push(rule);
                }
            }
        }
        Ok(previous)
    }

    pub fn ascend(&mut self, previous: usize) {
        self.0.truncate(previous);
    }

    pub fn allowed(&self, relative: &Path, directory: bool) -> bool {
        relative.file_name().is_some_and(|name| !protected(name))
            && self
                .0
                .iter()
                .rev()
                .find(|rule| rule.matches(relative, directory))
                .is_none_or(|rule| rule.include)
    }
}

pub fn path_allowed(root: &File, path: &Path) -> io::Result<bool> {
    path_allowed_as(root, path, false)
}

pub(crate) fn path_allowed_as(root: &File, path: &Path, is_directory: bool) -> io::Result<bool> {
    let mut prefix = PathBuf::new();
    let mut rules = Rules::default();
    let mut parts = path.iter().peekable();
    if path.components().count() > 64 {
        return Ok(false);
    }
    while let Some(part) = parts.next() {
        let directory = is_directory || parts.peek().is_some();
        let parent = linux::open_beneath(root, &prefix, true)?;
        rules.descend(&parent, &prefix)?;
        prefix.push(part);
        if !rules.allowed(&prefix, directory) {
            return Ok(false);
        }
    }
    Ok(!prefix.as_os_str().is_empty())
}

pub fn kind(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" | "py" | "go" | "js" | "jsx" | "ts" | "tsx" | "c" | "cpp" | "cc" | "cxx" | "hpp"
        | "hh" | "hxx" | "mjs" | "cjs" | "h" | "sh" | "bash" | "lua" | "rb" | "java" | "sql"
        | "cs" | "svelte" => "code",
        "yaml" | "yml" | "toml" | "json" | "ini" | "xml" | "cfg" | "conf" => "config",
        "log" => "log",
        "txt" | "md" | "rst" | "csv" | "tsv" => "text",
        "pdf" => "pdf",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" => "image",
        "wav" | "mp3" | "ogg" | "flac" => "audio",
        "mp4" | "webm" | "mkv" => "video",
        "ipynb" => "notebook",
        _ if path.file_name().is_some_and(|name| {
            matches!(
                name.to_str(),
                Some("README" | "Makefile" | "Dockerfile" | "LICENSE")
            )
        }) =>
        {
            "text"
        }
        _ => "file",
    }
}

pub fn body_allowed(kind: &str) -> bool {
    matches!(kind, "code" | "config" | "log" | "text")
}

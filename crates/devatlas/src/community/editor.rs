use super::{repository::Checkout, store, tools};
use crate::catalog::Root;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::Command,
};

const CODE: &str = "/usr/bin/code";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layout {
    pub schema: u32,
    pub tabs: Vec<Tab>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tab {
    pub path: String,
    pub group: u32,
    pub active: bool,
    pub dirty: bool,
    pub line: u32,
    pub column: u32,
}

impl Layout {
    pub fn validate(&self, dir: &File) -> io::Result<()> {
        if self.schema != 1
            || self.tabs.is_empty()
            || self.tabs.len() > 24
            || self.tabs.iter().filter(|tab| tab.active).count() > 1
        {
            return Err(store::error("editor layout exceeds supported limits"));
        }
        for tab in &self.tabs {
            if !(1..=3).contains(&tab.group)
                || tab.line > 1_000_000
                || tab.column > 100_000
                || tab.path.contains(':')
            {
                return Err(store::error(
                    "editor tab coordinates or path are unsupported",
                ));
            }
            store::file(dir, &tab.path, false)?;
        }
        Ok(())
    }

    pub fn preflight(&self, root: &Root, checkout: &Checkout) -> io::Result<()> {
        if !tools::program(CODE).is_file() {
            return Err(store::error("VS Code command is unavailable"));
        }
        self.validate(&root.open()?)?;
        for tab in &self.tabs {
            map_checkout(checkout, &tab.path)?;
        }
        Ok(())
    }

    pub fn open(&self, root: &Root, checkout: &Checkout) -> io::Result<()> {
        self.preflight(root, checkout)?;
        let dir = root.open()?;
        let mut command = Command::new(tools::program(CODE));
        // File-only launch avoids opening unreviewed workspace configuration or tasks.
        command.args(["--new-window", "--goto"]);
        let mut tabs = self.tabs.iter().collect::<Vec<_>>();
        tabs.sort_by_key(|tab| (tab.active, tab.group));
        for tab in tabs {
            let relative = map_checkout(checkout, &tab.path)?;
            store::file(&dir, &relative, false)?;
            let path = root.path.join(relative);
            let path = path
                .to_str()
                .filter(|value| !value.contains(':'))
                .ok_or_else(|| store::error("editor path cannot be expressed safely"))?;
            command.arg(format!(
                "{path}:{}:{}",
                tab.line.saturating_add(1),
                tab.column.saturating_add(1)
            ));
        }
        if !tools::bounded(&mut command, 15, 32 * 1024)?
            .status
            .success()
        {
            return Err(store::error("VS Code failed to open approved tabs"));
        }
        Ok(())
    }
}

pub(super) fn map_checkout(checkout: &Checkout, previous: &str) -> io::Result<String> {
    let path = Path::new(previous);
    let source = if checkout.source.worktree == "." {
        Path::new("")
    } else {
        Path::new(&checkout.source.worktree)
    };
    let relative = path
        .strip_prefix(source)
        .map_err(|_| store::error("adapter path is outside the saved Git worktree"))?;
    let target = if checkout.destination == "." {
        PathBuf::new()
    } else {
        PathBuf::from(&checkout.destination)
    };
    let joined = target.join(relative);
    Ok(if joined.as_os_str().is_empty() {
        ".".into()
    } else {
        joined.to_str().ok_or(io::ErrorKind::InvalidInput)?.into()
    })
}

use super::{editor::map_checkout, repository::Checkout, store, tools};
use crate::{catalog::Root, ipc::Locations};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, io, path::Path, process::Command};

const TMUX: &str = "/usr/bin/tmux";
const MAX_PANES: usize = 16;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layout {
    pub schema: u32,
    pub windows: Vec<Window>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    pub layout: String,
    pub panes: Vec<String>,
}

fn safe_fragment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl Layout {
    pub fn capture(root: &Root, session: &str) -> io::Result<Self> {
        if !safe_fragment(session) {
            return Err(store::error("invalid tmux session name"));
        }
        let mut command = Command::new(tools::program(TMUX));
        let target = format!("={session}:");
        let output = tools::bounded(
            command.args([
                "list-panes",
                "-s",
                "-t",
                &target,
                "-F",
                "#{window_index}\t#{pane_index}\t#{pane_current_path}\t#{window_layout}",
            ]),
            4,
            32 * 1024,
        )?;
        if !output.status.success() {
            return Err(store::error("tmux session could not be inspected"));
        }
        let text = std::str::from_utf8(&output.bytes)
            .map_err(|_| store::error("tmux emitted invalid paths"))?;
        let mut windows = BTreeMap::<u32, (String, BTreeMap<u32, String>)>::new();
        for row in text.lines() {
            let parts = row.split('\t').collect::<Vec<_>>();
            let [window, pane, absolute, layout] = parts.as_slice() else {
                return Err(store::error("unsupported tmux pane record"));
            };
            let relative = Path::new(absolute)
                .strip_prefix(&root.path)
                .map_err(|_| store::error("tmux panes must belong to the approved root"))?;
            let path = if relative.as_os_str().is_empty() {
                "."
            } else {
                relative
                    .to_str()
                    .ok_or_else(|| store::error("invalid tmux pane path"))?
            };
            let entry = windows
                .entry(window.parse().map_err(|_| io::ErrorKind::InvalidData)?)
                .or_insert_with(|| ((*layout).into(), BTreeMap::new()));
            entry.1.insert(
                pane.parse().map_err(|_| io::ErrorKind::InvalidData)?,
                path.into(),
            );
        }
        let found = Layout {
            schema: 1,
            windows: windows
                .into_values()
                .map(|(layout, panes)| Window {
                    layout,
                    panes: panes.into_values().collect(),
                })
                .collect(),
        };
        found.validate(&root.open()?)?;
        Ok(found)
    }

    pub fn validate(&self, dir: &File) -> io::Result<()> {
        if self.schema != 1
            || self.windows.is_empty()
            || self.windows.len() > MAX_PANES
            || self
                .windows
                .iter()
                .map(|entry| entry.panes.len())
                .sum::<usize>()
                > MAX_PANES
        {
            return Err(store::error("tmux layout exceeds its pane limit"));
        }
        for window in &self.windows {
            if window.panes.is_empty()
                || window.layout.len() > 1024
                || window.layout.is_empty()
                || !window
                    .layout
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || b"x,[]{}".contains(&byte))
            {
                return Err(store::error("unsupported tmux layout"));
            }
            for path in &window.panes {
                if path.contains('#') {
                    return Err(store::error("tmux formats in paths are unsupported"));
                }
                store::file(dir, path, true)?;
            }
        }
        Ok(())
    }

    pub fn preflight(&self, root: &Root, checkout: &Checkout) -> io::Result<()> {
        if !tools::program(TMUX).is_file() {
            return Err(store::error("tmux is unavailable"));
        }
        self.validate(&root.open()?)?;
        if root.path.to_string_lossy().contains('#') {
            return Err(store::error("tmux formats in root paths are unsupported"));
        }
        for window in &self.windows {
            for pane in &window.panes {
                map_checkout(checkout, pane)?;
            }
        }
        Ok(())
    }

    pub fn rebuild(
        &self,
        locations: &Locations,
        root: &Root,
        checkout: &Checkout,
        plan: &str,
    ) -> io::Result<()> {
        self.preflight(root, checkout)?;
        let dir = root.open()?;
        let socket = locations.runtime.join(format!("tmux-{}", &plan[..16]));
        if std::fs::symlink_metadata(&socket).is_ok() {
            return Err(store::error("tmux restore socket already exists"));
        }
        let run = |args: &[&str], cwd: Option<&Path>| -> io::Result<()> {
            let mut command = Command::new(tools::program(TMUX));
            let term = std::env::var("TERM")
                .ok()
                .filter(|term| safe_fragment(term))
                .unwrap_or_else(|| "xterm-256color".into());
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("TERM", term)
                .env("LC_ALL", "C")
                .args(["-f", "/dev/null", "-S"])
                .arg(&socket)
                .args(args);
            if let Some(cwd) = cwd {
                command
                    .arg("-c")
                    .arg(cwd)
                    .args(["/bin/bash", "--noprofile", "--norc", "-i"]);
            }
            if tools::bounded(&mut command, 5, 4096)?.status.success() {
                Ok(())
            } else {
                Err(store::error("tmux refused a reviewed restore step"))
            }
        };
        for (window_id, window) in self.windows.iter().enumerate() {
            let window_target = format!("devatlas:{window_id}");
            for (pane_index, path) in window.panes.iter().enumerate() {
                let path = map_checkout(checkout, path)?;
                store::file(&dir, &path, true)?;
                let cwd = root.path.join(path);
                if window_id == 0 && pane_index == 0 {
                    run(&["new-session", "-d", "-s", "devatlas"], Some(&cwd))?;
                } else if pane_index == 0 {
                    run(&["new-window", "-d", "-t", &window_target], Some(&cwd))?;
                } else {
                    run(&["split-window", "-d", "-t", &window_target], Some(&cwd))?;
                }
            }
            if window.panes.len() > 1 {
                run(
                    &["select-layout", "-t", &window_target, &window.layout],
                    None,
                )?;
            }
        }
        Ok(())
    }
}

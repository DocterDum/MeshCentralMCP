//! Where settings and data live.
//!
//! The settings file is the first of: `--config <file>`, `MESHMCP_CONFIG`, `.env`
//! in the working directory (running from a checkout), then `config.env` in the
//! per-user config folder (an installed copy), then `config.env` in the
//! machine-wide folder (`install --system`). Data files (HTTP token, TLS
//! certificates, audit log) live next to whichever settings file was loaded, so a
//! checkout keeps its data in place and an installed copy keeps it in its folder.
//! Settings can also come straight from the environment (e.g. an MCP client's
//! `env` block), with or without a file.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// Template written by `meshcentral-mcp init`.
const TEMPLATE: &str = include_str!("../.env.example");

pub struct Paths {
    /// The settings file that was loaded, if any.
    pub config: Option<PathBuf>,
    /// Folder for data files; relative data paths are resolved against it.
    pub data_dir: PathBuf,
}

impl Paths {
    /// `value` (or `default` when unset/empty) as a path, relative ones under `data_dir`.
    pub fn data(&self, value: Option<String>, default: &str) -> PathBuf {
        let v = value
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| default.to_string());
        let p = PathBuf::from(v.trim());
        if p.is_absolute() {
            p
        } else {
            self.data_dir.join(p)
        }
    }
}

/// The per-user config folder: `%APPDATA%\meshcentral-mcp`,
/// `~/Library/Application Support/meshcentral-mcp`, or
/// `$XDG_CONFIG_HOME/meshcentral-mcp` (default `~/.config/meshcentral-mcp`).
pub fn user_dir() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        var("APPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library").join("Application Support")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))?
    };
    Some(base.join("meshcentral-mcp"))
}

/// The machine-wide config folder (`install --system`):
/// `%ProgramData%\meshcentral-mcp`, or `/etc/meshcentral-mcp`.
pub fn machine_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("meshcentral-mcp")
    } else {
        PathBuf::from("/etc/meshcentral-mcp")
    }
}

fn load_file(path: &Path) -> Result<Paths> {
    if !path.is_file() {
        bail!("settings file {} does not exist", path.display());
    }
    dotenvy::from_path(path)
        .with_context(|| format!("reading settings from {}", path.display()))?;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let data_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(Paths {
        config: Some(path),
        data_dir,
    })
}

/// Find and load the settings file (see the module docs for the order).
pub fn load(explicit: Option<String>) -> Result<Paths> {
    if let Some(p) = explicit.or_else(|| {
        std::env::var("MESHMCP_CONFIG")
            .ok()
            .filter(|v| !v.is_empty())
    }) {
        return load_file(Path::new(&p));
    }
    let local = PathBuf::from(".env");
    if local.is_file() {
        return load_file(&local);
    }
    let user = user_dir();
    for dir in user.iter().cloned().chain([machine_dir()]) {
        let file = dir.join("config.env");
        if file.is_file() {
            return load_file(&file);
        }
    }
    Ok(Paths {
        config: None,
        data_dir: user.unwrap_or_else(|| PathBuf::from(".")),
    })
}

/// Create the per-user config folder and a template settings file in it (never
/// overwriting one). Returns the file's path and whether it was created.
pub fn init() -> Result<(PathBuf, bool)> {
    init_in(&user_dir().context("cannot work out the per-user config folder (no APPDATA/HOME)")?)
}

/// [`init`] in a given folder.
pub fn init_in(dir: &Path) -> Result<(PathBuf, bool)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join("config.env");
    if file.exists() {
        return Ok((file, false));
    }
    std::fs::write(&file, TEMPLATE).with_context(|| format!("writing {}", file.display()))?;
    Ok((file, true))
}

/// `text` (a settings file) with each `KEY=value` set: an existing line for the
/// key, commented out or not, is replaced; otherwise the line is appended.
pub fn set_keys(text: &str, pairs: &[(&str, String)]) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    for (key, value) in pairs {
        let new = format!("{key}={value}");
        let is_key = |l: &str, commented: bool| {
            let l = l.trim_start();
            let l = if commented {
                l.trim_start_matches('#').trim_start()
            } else {
                l
            };
            l.strip_prefix(key)
                .is_some_and(|r| r.trim_start().starts_with('='))
        };
        if let Some(i) = lines
            .iter()
            .position(|l| is_key(l, false))
            .or_else(|| lines.iter().position(|l| is_key(l, true)))
        {
            lines[i] = new;
        } else {
            lines.push(new);
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_keys_are_replaced_or_added() {
        let text = "A=1\n# MCP_LISTEN=0.0.0.0:8808\n# MCP_LISTEN_X=1\nB=2";
        assert_eq!(
            set_keys(
                text,
                &[
                    ("MCP_LISTEN", "[::1]".into()),
                    ("A", "3".into()),
                    ("C", "4".into())
                ]
            ),
            "A=3\nMCP_LISTEN=[::1]\n# MCP_LISTEN_X=1\nB=2\nC=4\n"
        );
    }

    #[test]
    fn relative_data_paths_live_next_to_the_settings() {
        let p = Paths {
            config: None,
            data_dir: PathBuf::from("base"),
        };
        assert_eq!(
            p.data(None, "audit.jsonl"),
            PathBuf::from("base").join("audit.jsonl")
        );
        assert_eq!(
            p.data(Some("  ".into()), "audit.jsonl"),
            PathBuf::from("base").join("audit.jsonl")
        );
        assert_eq!(
            p.data(Some("logs/a.jsonl".into()), "x"),
            PathBuf::from("base").join("logs/a.jsonl")
        );
        let abs = std::env::temp_dir().join("a.jsonl");
        assert_eq!(p.data(Some(abs.to_string_lossy().into_owned()), "x"), abs);
    }
}

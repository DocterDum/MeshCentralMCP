//! Settings (`config.toml`) and where they and the data files live.
//!
//! The settings file is the first of: `--config <file>`, `config.toml` in the
//! working directory (running from a checkout), then `config.toml` in the
//! per-user config folder (an installed copy), then `config.toml` in the
//! machine-wide folder (`install --system`). Data files (HTTP token, TLS
//! certificates, audit log) live next to whichever settings file was loaded, so a
//! checkout keeps its data in place and an installed copy keeps it in its folder.
//! `config.example.toml` documents every setting.

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Template written by `meshcentral-mcp init` and `install`.
const TEMPLATE: &str = include_str!("../config.example.toml");
pub const FILE_NAME: &str = "config.toml";
pub const DEFAULT_REPO: &str = "DocterDum/MeshCentralMCP";

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// MeshCentral servers by name, in file order.
    pub instances: IndexMap<String, Instance>,
    pub server: Server,
    pub audit: Audit,
    pub terminal: Terminal,
    pub desktop: Desktop,
    pub update: Update,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub url: String,
    pub token_user: String,
    pub token_pass: String,
    /// Skip TLS certificate verification (lab servers only).
    #[serde(default)]
    pub tls_insecure: bool,
}

#[derive(Debug, Default, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Stdio,
    Http,
    Https,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub transport: Transport,
    /// HTTP/HTTPS listen addresses; empty means all interfaces.
    pub listen: Vec<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// Extra names for the self-signed certificate.
    pub tls_names: Vec<String>,
    pub token_file: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Audit {
    pub log: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Terminal {
    /// Open terminal sessions allowed at once; 0 = unlimited.
    pub max_sessions: usize,
}

impl Default for Terminal {
    fn default() -> Self {
        Self { max_sessions: 10 }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Desktop {
    /// Close a remote-desktop connection unused for this many seconds.
    pub idle_secs: u64,
}

impl Default for Desktop {
    fn default() -> Self {
        Self { idle_secs: 120 }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Update {
    /// Check for a newer release at startup.
    pub check: bool,
    pub repo: String,
}

impl Default for Update {
    fn default() -> Self {
        Self {
            check: true,
            repo: DEFAULT_REPO.to_string(),
        }
    }
}

impl Settings {
    /// Parse settings text without checking the instances (enough for `update`
    /// and `install`, which don't connect anywhere).
    pub fn parse_unchecked(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|e| anyhow::anyhow!("{}", e.to_string().trim_end()))
    }

    /// Parse and check settings text.
    pub fn parse(text: &str) -> Result<Self> {
        let s = Self::parse_unchecked(text)?;
        s.check()?;
        Ok(s)
    }

    fn check(&self) -> Result<()> {
        if self.instances.is_empty() {
            bail!(
                "no MeshCentral server configured: add an [instances.<name>] table with url, token_user and token_pass"
            );
        }
        for (i, (name, inst)) in self.instances.iter().enumerate() {
            if name.trim().is_empty() {
                bail!("instance names can't be empty");
            }
            if name.contains(':') {
                bail!(
                    "instance name '{name}' can't contain ':' (it separates the name from a device id)"
                );
            }
            if let Some(other) = self
                .instances
                .keys()
                .take(i)
                .find(|o| o.eq_ignore_ascii_case(name))
            {
                bail!("instance names '{other}' and '{name}' differ only in case");
            }
            for (key, v) in [
                ("url", &inst.url),
                ("token_user", &inst.token_user),
                ("token_pass", &inst.token_pass),
            ] {
                if v.trim().is_empty() {
                    bail!("[instances.{name}] {key} is empty");
                }
            }
            crate::mesh::control_url(&inst.url)
                .with_context(|| format!("[instances.{name}] url"))?;
        }
        if self.server.tls_cert.is_some() != self.server.tls_key.is_some() {
            bail!("[server] tls_cert and tls_key must be given together");
        }
        Ok(())
    }
}

pub struct Paths {
    /// The settings file that was loaded.
    pub config: PathBuf,
    /// Folder for data files; relative data paths are resolved against it.
    pub data_dir: PathBuf,
}

impl Paths {
    /// `value` (or `default` when unset/empty) as a path, relative ones under `data_dir`.
    pub fn data(&self, value: Option<&str>, default: &str) -> PathBuf {
        let v = value.filter(|v| !v.trim().is_empty()).unwrap_or(default);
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

/// Where to look for the settings file, in order.
fn candidates() -> Vec<PathBuf> {
    let mut c = vec![PathBuf::from(FILE_NAME)];
    c.extend(user_dir().map(|d| d.join(FILE_NAME)));
    c.push(machine_dir().join(FILE_NAME));
    c
}

/// The settings file to use (see the module docs for the order), if any.
pub fn find(explicit: Option<&str>) -> Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        let p = PathBuf::from(p);
        if !p.is_file() {
            bail!("settings file {} does not exist", p.display());
        }
        return Ok(Some(p));
    }
    Ok(candidates().into_iter().find(|f| f.is_file()))
}

/// Read and parse a settings file; errors name the file.
fn read(path: &Path, checked: bool) -> Result<Settings> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let parsed = if checked {
        Settings::parse(&text)
    } else {
        Settings::parse_unchecked(&text)
    };
    parsed.with_context(|| format!("invalid settings in {}", path.display()))
}

/// Settings from `path` without checking the instances; defaults if there is no
/// file or it can't be read.
pub fn read_lenient(path: Option<&Path>) -> Settings {
    path.and_then(|p| read(p, false).ok()).unwrap_or_default()
}

/// Find, load and check the settings file.
pub fn load(explicit: Option<&str>) -> Result<(Settings, Paths)> {
    let Some(path) = find(explicit)? else {
        bail!(
            "no settings file found (looked for {}); run `meshcentral-mcp init` to create one, or pass --config <file>",
            candidates()
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    let settings = read(&path, true)?;
    let path = path.canonicalize().unwrap_or(path);
    let data_dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((
        settings,
        Paths {
            config: path,
            data_dir,
        },
    ))
}

/// Create the per-user config folder and a template settings file in it (never
/// overwriting one). Returns the file's path and whether it was created.
pub fn init() -> Result<(PathBuf, bool)> {
    init_in(&user_dir().context("cannot work out the per-user config folder (no APPDATA/HOME)")?)
}

/// [`init`] in a given folder.
pub fn init_in(dir: &Path) -> Result<(PathBuf, bool)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join(FILE_NAME);
    if file.exists() {
        return Ok((file, false));
    }
    std::fs::write(&file, TEMPLATE).with_context(|| format!("writing {}", file.display()))?;
    Ok((file, true))
}

/// A value to set in the `[server]` table.
pub enum Value {
    Str(String),
    List(Vec<String>),
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Str(s) => write!(f, "{}", toml_edit::Value::from(s.as_str())),
            Value::List(l) => write!(
                f,
                "{}",
                toml_edit::Value::Array(l.iter().map(String::as_str).collect())
            ),
        }
    }
}

/// `text` (a settings file) with each `[server]` key set, keeping comments and
/// the rest of the file.
pub fn set_server_keys(text: &str, pairs: &[(&str, Value)]) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let server = doc
        .entry("server")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .context("[server] is not a table")?;
    for (key, value) in pairs {
        let v = match value {
            Value::Str(s) => toml_edit::value(s.as_str()),
            Value::List(l) => {
                toml_edit::value(l.iter().map(String::as_str).collect::<toml_edit::Array>())
            }
        };
        server.insert(key, v);
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = r#"
[instances.alm-it]
url = "https://mc.example.com"
token_user = "~t:u1"
token_pass = "p1"

[instances."Lab Server"]
url = "https://172.25.169.69:4443"
token_user = "u2"
token_pass = "p2"
tls_insecure = true
"#;

    #[test]
    fn the_example_parses() {
        let s = Settings::parse(TEMPLATE).unwrap();
        assert_eq!(s.instances.len(), 1);
        assert_eq!(s.instances["main"].url, "https://mesh.example.com");
        // Every commented-out setting in the example is a real key.
        let mut section = "";
        let mut uncommented = Vec::new();
        for l in TEMPLATE.lines() {
            if l.starts_with('[') {
                section = l;
            }
            uncommented.push(match l.strip_prefix("# ") {
                Some(r)
                    if r.split_once(" = ").is_some_and(|(k, _)| {
                        k.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                    }) && (!section.starts_with("[instances")
                        || r.starts_with("tls_insecure")) =>
                {
                    r
                }
                _ => l,
            });
        }
        let s = Settings::parse(&uncommented.join("\n")).unwrap();
        assert_eq!(s.server.transport, Transport::Https);
        assert_eq!(s.server.listen, ["127.0.0.1", "[::1]"]);
        assert_eq!(s.server.tls_names, ["mcp.example.com"]);
        assert_eq!(s.terminal.max_sessions, 10);
        assert!(s.instances["main"].tls_insecure);
    }

    #[test]
    fn the_readme_example_parses() {
        let readme = include_str!("../README.md");
        let start = readme.find("### Settings").unwrap();
        let block = readme[start..].split("```toml").nth(1).unwrap();
        let block = block.split("```").next().unwrap();
        let s = Settings::parse(block).unwrap();
        let names: Vec<_> = s.instances.keys().collect();
        assert_eq!(names, ["acme", "lab"]);
        assert_eq!(s.terminal.max_sessions, Terminal::default().max_sessions);
        assert_eq!(s.desktop.idle_secs, Desktop::default().idle_secs);
        assert_eq!(s.update.repo, DEFAULT_REPO);
    }

    #[test]
    fn a_single_instance_with_defaults() {
        let s = Settings::parse(
            "[instances.only]\nurl = \"https://m.example\"\ntoken_user = \"u\"\ntoken_pass = \"p\"\n",
        )
        .unwrap();
        assert_eq!(s.instances.len(), 1);
        assert!(!s.instances["only"].tls_insecure);
        assert_eq!(s.server.transport, Transport::Stdio);
        assert!(s.server.listen.is_empty());
        assert!(s.server.tls_cert.is_none() && s.server.token_file.is_none());
        assert!(s.audit.log.is_none());
        assert_eq!(s.terminal.max_sessions, 10);
        assert_eq!(s.desktop.idle_secs, 120);
        assert!(s.update.check);
        assert_eq!(s.update.repo, DEFAULT_REPO);
    }

    #[test]
    fn instance_names_are_kept_verbatim_and_in_order() {
        let s = Settings::parse(TWO).unwrap();
        let names: Vec<_> = s.instances.keys().collect();
        assert_eq!(names, ["alm-it", "Lab Server"]);
        assert!(!s.instances["alm-it"].tls_insecure);
        assert!(s.instances["Lab Server"].tls_insecure);
    }

    #[test]
    fn bad_instances_are_rejected() {
        let one = |name: &str| {
            format!(
                "[instances.\"{name}\"]\nurl = \"https://m\"\ntoken_user = \"u\"\ntoken_pass = \"p\"\n"
            )
        };
        let e = Settings::parse(&one("a:b")).unwrap_err().to_string();
        assert!(e.contains("a:b") && e.contains("':'"), "{e}");
        assert!(Settings::parse(&one("")).is_err());
        assert!(Settings::parse(&format!("{}{}", one("Lab"), one("lab"))).is_err());
        let e = Settings::parse("[server]\n").unwrap_err().to_string();
        assert!(e.contains("[instances.<name>]"), "{e}");
        let e = Settings::parse("[instances.a]\nurl = \"https://m\"\ntoken_user = \"u\"\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("token_pass"), "{e}");
        let e = Settings::parse(&one("a").replace("https://m", "mesh.example")).unwrap_err();
        assert!(format!("{e:#}").contains("https://"), "{e:#}");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let e = Settings::parse(&format!("{TWO}\n[server]\ntransprt = \"http\"\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("transprt"), "{e}");
        let e = Settings::parse(&TWO.replace("tls_insecure", "tls_insecur"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("tls_insecur"), "{e}");
        assert!(Settings::parse(&format!("{TWO}\n[logging]\nx = 1\n")).is_err());
        assert!(Settings::parse(&format!("{TWO}\n[server]\ntransport = \"ftp\"\n")).is_err());
    }

    #[test]
    fn errors_name_the_file() {
        let dir = std::env::temp_dir().join(format!("meshmcp-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(FILE_NAME);
        std::fs::write(&f, "[server]\nport = 1\n").unwrap();
        let e = load(Some(f.to_str().unwrap())).err().unwrap();
        let msg = format!("{e:#}");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(msg.contains(FILE_NAME) && msg.contains("port"), "{msg}");
    }

    #[test]
    fn server_keys_are_set_keeping_comments() {
        let out = set_server_keys(
            TEMPLATE,
            &[
                (
                    "listen",
                    Value::List(vec!["127.0.0.1".into(), "[::1]:9000".into()]),
                ),
                ("tls_names", Value::List(vec!["mcp.example.com".into()])),
                ("tls_cert", Value::Str(r"C:\certs\a.pem".into())),
                ("tls_key", Value::Str(r"C:\certs\k.pem".into())),
            ],
        )
        .unwrap();
        assert!(out.contains("# Most terminal sessions"));
        let s = Settings::parse(&out).unwrap();
        assert_eq!(s.server.listen, ["127.0.0.1", "[::1]:9000"]);
        assert_eq!(s.server.tls_names, ["mcp.example.com"]);
        assert_eq!(s.server.tls_cert.as_deref(), Some(r"C:\certs\a.pem"));
        // No [server] table yet: one is added.
        let out = set_server_keys(TWO, &[("listen", Value::List(vec!["::".into()]))]).unwrap();
        assert_eq!(Settings::parse(&out).unwrap().server.listen, ["::"]);
    }

    #[test]
    fn relative_data_paths_live_next_to_the_settings() {
        let p = Paths {
            config: PathBuf::from("base").join(FILE_NAME),
            data_dir: PathBuf::from("base"),
        };
        assert_eq!(
            p.data(None, "audit.jsonl"),
            PathBuf::from("base").join("audit.jsonl")
        );
        assert_eq!(
            p.data(Some("  "), "audit.jsonl"),
            PathBuf::from("base").join("audit.jsonl")
        );
        assert_eq!(
            p.data(Some("logs/a.jsonl"), "x"),
            PathBuf::from("base").join("logs/a.jsonl")
        );
        let abs = std::env::temp_dir().join("a.jsonl");
        assert_eq!(p.data(abs.to_str(), "x"), abs);
    }
}

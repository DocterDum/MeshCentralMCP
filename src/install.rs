//! `install` / `uninstall`.
//!
//! `install` copies the running program to a fixed folder, creates the settings
//! file, optionally runs the server at startup in HTTP/HTTPS mode (Windows
//! scheduled task, systemd unit, launchd job) and offers to add a stdio entry
//! to Claude Desktop / Claude Code. `uninstall` undoes that; settings and data
//! stay unless `--purge`.

use crate::{config, http};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const NAME: &str = "meshcentral-mcp";
/// Name of the entry in the Claude configs' `mcpServers`.
const ENTRY: &str = "meshcentral";
const LAUNCHD_LABEL: &str = "io.github.docterdum.meshcentral-mcp";

pub struct Options {
    pub system: bool,
    pub http: Option<Vec<String>>,
    pub https: Option<Vec<String>>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub tls_names: Option<String>,
    /// `None`: ask on an interactive terminal.
    pub add_to_claude: Option<bool>,
    /// Print the startup registration instead of performing it.
    pub dry_run: bool,
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home() -> Result<PathBuf> {
    env_path(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .context("cannot work out the home folder")
}

/// Where the program is installed.
fn program_dir(system: bool) -> Result<PathBuf> {
    Ok(match (cfg!(windows), system) {
        (true, false) => env_path("LOCALAPPDATA")
            .context("LOCALAPPDATA is not set")?
            .join("Programs")
            .join(NAME),
        (true, true) => env_path("ProgramFiles")
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
            .join(NAME),
        (false, false) => home()?.join(".local").join("share").join(NAME),
        (false, true) => PathBuf::from("/opt").join(NAME),
    })
}

fn settings_dir(system: bool) -> Result<PathBuf> {
    if system {
        Ok(config::machine_dir())
    } else {
        config::user_dir().context("cannot work out the per-user config folder (no APPDATA/HOME)")
    }
}

fn exe_name() -> String {
    format!("{NAME}{}", std::env::consts::EXE_SUFFIX)
}

fn create_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            anyhow::anyhow!(
                "no permission to create {}: installing for all users (--system) needs an \
                 elevated prompt (Run as administrator) or sudo",
                dir.display()
            )
        } else {
            anyhow::Error::new(e).context(format!("creating {}", dir.display()))
        }
    })
}

/// Copy the running program to `target`. An existing copy (which may be
/// running) is moved aside to `.old` first, as `update` does.
fn copy_self(target: &Path) -> Result<()> {
    let me = std::env::current_exe().context("finding this program's path")?;
    if let (Ok(a), Ok(b)) = (me.canonicalize(), target.canonicalize())
        && a == b
    {
        return Ok(());
    }
    if target.exists() {
        let old = target.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old)
            .with_context(|| format!("moving the existing {} aside", target.display()))?;
    }
    std::fs::copy(&me, target).with_context(|| format!("copying to {}", target.display()))?;
    Ok(())
}

/// Make the machine-wide settings folder readable only by administrators and
/// the service account: it holds MeshCentral login tokens.
fn restrict(dir: &Path) -> Result<()> {
    if cfg!(windows) {
        // SYSTEM and Administrators only, inherited by everything inside.
        let out = Command::new("icacls")
            .arg(dir)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
            ])
            .output()
            .context("running icacls")?;
        anyhow::ensure!(
            out.status.success(),
            "icacls failed on {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn install(o: Options) -> Result<()> {
    anyhow::ensure!(
        o.http.is_none() || o.https.is_none(),
        "use either --http or --https, not both"
    );
    let mode = match (o.http, o.https) {
        (Some(a), _) => Some(("http", a)),
        (_, Some(a)) => Some(("https", a)),
        _ => None,
    };
    if let Some((_, addrs)) = &mode {
        http::parse_listen(addrs)?;
    }
    anyhow::ensure!(
        o.tls_cert.is_some() == o.tls_key.is_some(),
        "--tls-cert and --tls-key must be given together"
    );

    let dir = program_dir(o.system)?;
    create_dir(&dir)?;
    let exe = dir.join(exe_name());
    copy_self(&exe)?;

    let sdir = settings_dir(o.system)?;
    let new_dir = !sdir.exists();
    create_dir(&sdir)?;
    if o.system && new_dir {
        restrict(&sdir)?;
    }
    let (file, created) = config::init_in(&sdir)?;
    let abs = |p: &str| -> Result<String> {
        let p = std::path::absolute(p).with_context(|| format!("resolving {p}"))?;
        anyhow::ensure!(p.is_file(), "{} does not exist", p.display());
        Ok(p.to_string_lossy().into_owned())
    };
    let list = |v: &[String]| {
        config::Value::List(
            v.iter()
                .flat_map(|s| s.split([',', ' ']))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        )
    };
    let mut pairs = Vec::new();
    if let Some((_, addrs)) = &mode
        && !addrs.is_empty()
    {
        pairs.push(("listen", list(addrs)));
    }
    if let (Some(c), Some(k)) = (&o.tls_cert, &o.tls_key) {
        pairs.push(("tls_cert", config::Value::Str(abs(c)?)));
        pairs.push(("tls_key", config::Value::Str(abs(k)?)));
    }
    if let Some(n) = &o.tls_names {
        pairs.push(("tls_names", list(std::slice::from_ref(n))));
    }
    if !pairs.is_empty() {
        let text = std::fs::read_to_string(&file)?;
        let text = config::set_server_keys(&text, &pairs)
            .with_context(|| format!("updating [server] in {}", file.display()))?;
        std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
    }

    println!("Installed {}", exe.display());
    println!(
        "Settings: {} ({})",
        file.display(),
        if created {
            "created: fill in the MeshCentral settings"
        } else {
            "existing file kept"
        }
    );
    if created && sdir.join("config.env").is_file() {
        println!(
            "  {} is no longer read: copy its settings into {}",
            sdir.join("config.env").display(),
            file.display()
        );
    }
    for (k, v) in &pairs {
        println!("  set [server] {k} = {v}");
    }

    if let Some((scheme, addrs)) = &mode {
        register(o.system, &exe, scheme, &file, o.dry_run)?;
        let settings = config::read_lenient(Some(&file));
        let addrs = if addrs.is_empty() {
            settings.server.listen.clone()
        } else {
            addrs.clone()
        };
        let host = http::host_name().unwrap_or_else(|| "localhost".into());
        let mut urls: Vec<String> = Vec::new();
        for a in http::parse_listen(&addrs)? {
            let h = match a.ip() {
                ip if ip.is_unspecified() => host.clone(),
                std::net::IpAddr::V6(ip) => format!("[{ip}]"),
                ip => ip.to_string(),
            };
            let url = format!("{scheme}://{h}:{}/mcp", a.port());
            if !urls.contains(&url) {
                println!("URL: {url}");
                urls.push(url);
            }
        }
        let paths = config::Paths {
            config: file.clone(),
            data_dir: sdir.clone(),
        };
        println!(
            "Bearer token: created on first start in {}",
            paths
                .data(settings.server.token_file.as_deref(), "mcp-http-token.txt")
                .display()
        );
        println!("Claude configs not changed (only stdio entries are added automatically).");
        return Ok(());
    }

    let add = match o.add_to_claude {
        Some(a) => a,
        None => ask("Add meshcentral to Claude Desktop / Claude Code config?"),
    };
    if !add {
        println!("Claude configs not changed (--add-to-claude adds a stdio entry).");
        return Ok(());
    }
    let files = claude_configs();
    if files.is_empty() {
        println!("No Claude Desktop or Claude Code config file found; nothing added.");
    }
    let exe_s = exe.to_string_lossy().into_owned();
    for f in files {
        let mut result = Added::Same;
        match edit_json(&f, |v| {
            result = add_entry(v, &exe_s)?;
            Ok(result == Added::New)
        }) {
            Ok(_) => println!(
                "{}: {}",
                f.display(),
                match result {
                    Added::New => "added \"meshcentral\" (restart Claude to use it)",
                    Added::Same => "\"meshcentral\" already points here",
                    Added::Other => "has a different \"meshcentral\" entry; left unchanged",
                }
            ),
            Err(e) => println!("{}: not changed: {e:#}", f.display()),
        }
    }
    Ok(())
}

pub fn uninstall(system: bool, purge: bool, dry_run: bool) -> Result<()> {
    unregister(system, dry_run)?;

    for f in claude_configs() {
        match edit_json(&f, |v| Ok(remove_entry(v))) {
            Ok(true) => println!("{}: removed \"meshcentral\"", f.display()),
            Ok(false) => {}
            Err(e) => println!("{}: not changed: {e:#}", f.display()),
        }
    }

    let dir = program_dir(system)?;
    if dir.exists() {
        remove_program_dir(&dir)?;
    }
    if purge {
        let sdir = settings_dir(system)?;
        if sdir.exists() {
            std::fs::remove_dir_all(&sdir)
                .with_context(|| format!("removing {}", sdir.display()))?;
            println!("Removed {}", sdir.display());
        }
    } else if let Ok(sdir) = settings_dir(system) {
        println!(
            "Settings and data kept in {} (--purge removes them)",
            sdir.display()
        );
    }
    Ok(())
}

/// Remove the program folder. On Windows the running program can't delete
/// itself, so if it is inside, a short-lived `cmd` removes the folder once
/// this process has exited.
fn remove_program_dir(dir: &Path) -> Result<()> {
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok());
    let inside = match (&me, dir.canonicalize()) {
        (Some(me), Ok(d)) => me.starts_with(d),
        _ => false,
    };
    if !(cfg!(windows) && inside) {
        std::fs::remove_dir_all(dir).with_context(|| {
            format!(
                "removing {} (close Claude and anything else using it first)",
                dir.display()
            )
        })?;
        println!("Removed {}", dir.display());
        return Ok(());
    }
    remove_later(dir)?;
    println!("{} will be removed in a few seconds", dir.display());
    Ok(())
}

#[cfg(windows)]
fn remove_later(dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let d = dir.display();
    // Retry for up to ~30 s: the folder is free once this process exits.
    Command::new("cmd")
        .raw_arg(format!(
            "/d /c for /l %i in (1,1,15) do (ping -n 3 127.0.0.1 >nul & \
             rmdir /s /q \"{d}\" 2>nul & if not exist \"{d}\" exit)"
        ))
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("starting cmd to remove the program folder")?;
    Ok(())
}

#[cfg(not(windows))]
fn remove_later(dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
}

fn ask(question: &str) -> bool {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

// ---- Startup registration ----

/// Run a command, or in a dry run only show it.
fn run(cmd: &mut Command, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("[dry run] would run: {cmd:?}");
        return Ok(());
    }
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} failed: {}{}",
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(())
}

/// Write a startup file, or in a dry run only show it.
fn write_file(path: &Path, text: &str, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("[dry run] would write {}:\n{text}", path.display());
        return Ok(());
    }
    if let Some(d) = path.parent() {
        create_dir(d)?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn task_name(system: bool) -> String {
    if system {
        NAME.to_string()
    } else {
        format!("{NAME}-{}", std::env::var("USERNAME").unwrap_or_default())
    }
}

fn systemd_unit(system: bool) -> Result<PathBuf> {
    Ok(if system {
        PathBuf::from("/etc/systemd/system")
    } else {
        env_path("XDG_CONFIG_HOME")
            .map_or_else(|| home().map(|h| h.join(".config")), Ok)?
            .join("systemd")
            .join("user")
    }
    .join(format!("{NAME}.service")))
}

fn launchd_plist(system: bool) -> Result<PathBuf> {
    Ok(if system {
        PathBuf::from("/Library/LaunchDaemons")
    } else {
        home()?.join("Library").join("LaunchAgents")
    }
    .join(format!("{LAUNCHD_LABEL}.plist")))
}

/// Start `exe --<scheme> --config <settings>` at startup: per user at logon
/// (Windows), login session (systemd user unit) or login (LaunchAgent); with
/// `system`, at boot (SYSTEM task, system unit, LaunchDaemon).
fn register(system: bool, exe: &Path, scheme: &str, settings: &Path, dry_run: bool) -> Result<()> {
    let flag = format!("--{scheme}");
    let pre = if dry_run { "[dry run] " } else { "" };
    if cfg!(windows) {
        let name = task_name(system);
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        );
        let (trigger, principal) = if system {
            (
                "<BootTrigger><Enabled>true</Enabled></BootTrigger>".to_string(),
                "<UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel>".to_string(),
            )
        } else {
            let u = xml_escape(&user);
            (
                format!("<LogonTrigger><Enabled>true</Enabled><UserId>{u}</UserId></LogonTrigger>"),
                format!(
                    "<UserId>{u}</UserId><LogonType>InteractiveToken</LogonType>\
                     <RunLevel>LeastPrivilege</RunLevel>"
                ),
            )
        };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>meshcentral-mcp MCP server ({scheme})</Description></RegistrationInfo>
  <Triggers>{trigger}</Triggers>
  <Principals><Principal id="Author">{principal}</Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
            xml_escape(&exe.to_string_lossy()),
            xml_escape(&format!("{flag} --config \"{}\"", settings.display()))
        );
        let xml_file = std::env::temp_dir().join(format!("{NAME}-task-{}.xml", std::process::id()));
        if dry_run {
            println!("[dry run] task XML:\n{xml}");
        } else {
            // schtasks reads the file most reliably as UTF-16 with a BOM.
            let mut bytes = vec![0xFF, 0xFE];
            bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
            std::fs::write(&xml_file, bytes)?;
        }
        let created = run(
            Command::new("schtasks")
                .args(["/Create", "/F", "/TN", &name, "/XML"])
                .arg(&xml_file),
            dry_run,
        );
        let _ = std::fs::remove_file(&xml_file);
        created?;
        run(
            Command::new("schtasks").args(["/Run", "/TN", &name]),
            dry_run,
        )?;
        println!(
            "{pre}Registered scheduled task \"{name}\" ({}), started now",
            if system {
                "at boot, as SYSTEM"
            } else {
                "at logon of this user"
            }
        );
    } else if cfg!(target_os = "macos") {
        let plist = launchd_plist(system)?;
        let log = settings.with_file_name("server.log");
        let text = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>{flag}</string><string>--config</string><string>{}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
            xml_escape(&exe.to_string_lossy()),
            xml_escape(&settings.to_string_lossy()),
            xml_escape(&log.to_string_lossy()),
        );
        write_file(&plist, &text, dry_run)?;
        run(
            Command::new("launchctl").args(["load", "-w"]).arg(&plist),
            dry_run,
        )?;
        println!(
            "{pre}Registered {} (log: {})",
            plist.display(),
            log.display()
        );
    } else {
        let unit = systemd_unit(system)?;
        let q = |p: &Path| format!("\"{}\"", p.display().to_string().replace('%', "%%"));
        let text = format!(
            "[Unit]\nDescription=meshcentral-mcp MCP server\n\
             After=network-online.target\nWants=network-online.target\n\n\
             [Service]\nExecStart={} {flag} --config {}\nRestart=on-failure\nRestartSec=5\n\n\
             [Install]\nWantedBy={}\n",
            q(exe),
            q(settings),
            if system {
                "multi-user.target"
            } else {
                "default.target"
            }
        );
        write_file(&unit, &text, dry_run)?;
        let ctl = || {
            let mut c = Command::new("systemctl");
            if !system {
                c.arg("--user");
            }
            c
        };
        run(ctl().arg("daemon-reload"), dry_run)?;
        run(
            ctl().args(["enable", "--now", &format!("{NAME}.service")]),
            dry_run,
        )?;
        println!("{pre}Registered and started {}", unit.display());
        if !system {
            println!(
                "A user unit runs while you are logged in; `loginctl enable-linger` starts it at boot."
            );
        }
    }
    Ok(())
}

/// Remove what [`register`] set up, if it is there.
fn unregister(system: bool, dry_run: bool) -> Result<()> {
    let pre = if dry_run { "[dry run] " } else { "" };
    if cfg!(windows) {
        let name = task_name(system);
        let exists = Command::new("schtasks")
            .args(["/Query", "/TN", &name])
            .output()
            .is_ok_and(|o| o.status.success());
        if !exists && !dry_run {
            return Ok(());
        }
        let _ = run(
            Command::new("schtasks").args(["/End", "/TN", &name]),
            dry_run,
        );
        run(
            Command::new("schtasks").args(["/Delete", "/F", "/TN", &name]),
            dry_run,
        )?;
        println!("{pre}Removed scheduled task \"{name}\"");
    } else if cfg!(target_os = "macos") {
        let plist = launchd_plist(system)?;
        if !plist.exists() && !dry_run {
            return Ok(());
        }
        let _ = run(
            Command::new("launchctl").args(["unload", "-w"]).arg(&plist),
            dry_run,
        );
        if !dry_run {
            std::fs::remove_file(&plist)?;
        }
        println!("{pre}Removed {}", plist.display());
    } else {
        let unit = systemd_unit(system)?;
        if !unit.exists() && !dry_run {
            return Ok(());
        }
        let ctl = || {
            let mut c = Command::new("systemctl");
            if !system {
                c.arg("--user");
            }
            c
        };
        let _ = run(
            ctl().args(["disable", "--now", &format!("{NAME}.service")]),
            dry_run,
        );
        if !dry_run {
            std::fs::remove_file(&unit)?;
        }
        let _ = run(ctl().arg("daemon-reload"), dry_run);
        println!("{pre}Removed {}", unit.display());
    }
    Ok(())
}

// ---- Claude configs ----

/// Existing Claude Desktop and Claude Code (`~/.claude.json`) config files.
fn claude_configs() -> Vec<PathBuf> {
    const DESKTOP: &str = "claude_desktop_config.json";
    let mut files = Vec::new();
    if cfg!(windows) {
        if let Some(d) = env_path("APPDATA") {
            files.push(d.join("Claude").join(DESKTOP));
        }
        // Microsoft Store (MSIX) installs: one folder per package.
        if let Some(d) = env_path("LOCALAPPDATA")
            && let Ok(entries) = std::fs::read_dir(d.join("Claude-Data"))
        {
            files.extend(entries.flatten().map(|e| e.path().join(DESKTOP)));
        }
    } else if let Ok(h) = home() {
        files.push(if cfg!(target_os = "macos") {
            h.join("Library/Application Support/Claude").join(DESKTOP)
        } else {
            env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| h.join(".config"))
                .join("Claude")
                .join(DESKTOP)
        });
    }
    if let Ok(h) = home() {
        files.push(h.join(".claude.json"));
    }
    files.retain(|f| f.is_file());
    files
}

/// Parse a JSON file, apply `f`, and if it reports a change, back the file up
/// to `<file>.bak` and write the result.
fn edit_json(path: &Path, f: impl FnOnce(&mut Value) -> Result<bool>) -> Result<bool> {
    let text = std::fs::read_to_string(path)?;
    let mut v: Value = serde_json::from_str(&text).context("not valid JSON")?;
    if !f(&mut v)? {
        return Ok(false);
    }
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    std::fs::copy(path, &bak).context("writing the .bak copy")?;
    std::fs::write(path, serde_json::to_string_pretty(&v)? + "\n")?;
    Ok(true)
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Added {
    New,
    /// Already there with this command.
    Same,
    /// A different `meshcentral` entry exists; it is left alone.
    Other,
}

/// Add `"meshcentral": {"command": exe}` to the top-level `mcpServers`.
fn add_entry(v: &mut Value, exe: &str) -> Result<Added> {
    let servers = v
        .as_object_mut()
        .context("the file is not a JSON object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("\"mcpServers\" is not an object")?;
    Ok(match servers.get(ENTRY) {
        Some(e) if e.get("command").and_then(Value::as_str) == Some(exe) => Added::Same,
        Some(_) => Added::Other,
        None => {
            servers.insert(ENTRY.into(), json!({ "command": exe }));
            Added::New
        }
    })
}

/// Remove `meshcentral` from the top-level `mcpServers`; true if it was there.
fn remove_entry(v: &mut Value) -> bool {
    v.get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .is_some_and(|m| m.shift_remove(ENTRY).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_entry_is_added_without_touching_the_rest() {
        let mut v = json!({"theme": "dark", "projects": {"x": {"mcpServers": {}}}});
        assert_eq!(add_entry(&mut v, "C:\\m.exe").unwrap(), Added::New);
        assert_eq!(
            v,
            json!({
                "theme": "dark",
                "projects": {"x": {"mcpServers": {}}},
                "mcpServers": {"meshcentral": {"command": "C:\\m.exe"}}
            })
        );
        assert_eq!(add_entry(&mut v, "C:\\m.exe").unwrap(), Added::Same);
        assert_eq!(add_entry(&mut v, "/other").unwrap(), Added::Other);
        assert_eq!(v["mcpServers"]["meshcentral"]["command"], "C:\\m.exe");

        let mut v = json!({"mcpServers": {"a": {"command": "a"}}});
        add_entry(&mut v, "m").unwrap();
        let keys: Vec<_> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["a", "meshcentral"]);

        assert!(add_entry(&mut json!([]), "m").is_err());
        assert!(add_entry(&mut json!({"mcpServers": 1}), "m").is_err());
    }

    #[test]
    fn claude_entry_is_removed_at_top_level_only() {
        let mut v = json!({
            "mcpServers": {"a": {}, "meshcentral": {"type": "http"}, "b": {}},
            "projects": {"x": {"mcpServers": {"meshcentral": {}}}}
        });
        assert!(remove_entry(&mut v));
        assert!(!remove_entry(&mut v));
        assert_eq!(
            v,
            json!({
                "mcpServers": {"a": {}, "b": {}},
                "projects": {"x": {"mcpServers": {"meshcentral": {}}}}
            })
        );
        let keys: Vec<_> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["a", "b"]);
        assert!(!remove_entry(&mut json!({})));
        assert!(!remove_entry(&mut json!({"mcpServers": []})));
    }
}

mod audit;
mod config;
mod desktop;
mod details;
mod files;
mod fleet;
mod http;
mod install;
mod mesh;
mod server;
mod terminal;
mod update;
mod ws;

use anyhow::{Context, Result};
use fleet::Fleet;
use rmcp::ServiceExt;
use server::{Config, MeshServer};
use std::sync::Arc;

const USAGE: &str = "\
meshcentral-mcp: MCP server for MeshCentral

Usage:
  meshcentral-mcp                      serve MCP over stdio (default)
  meshcentral-mcp --http [addrs]       serve over HTTP  (default: all IPv4 and IPv6 addresses, port 8808)
  meshcentral-mcp --https [addrs]      serve over HTTPS (--tls-cert/--tls-key, or a self-signed cert)
  meshcentral-mcp init                 create a settings file in the per-user config folder
  meshcentral-mcp install [options]    install this program (see below)
  meshcentral-mcp uninstall [--system] [--purge] [--dry-run]
  meshcentral-mcp update               install the latest signed release (--check: only report)
  meshcentral-mcp update --rollback    go back to the version before the last update
  meshcentral-mcp --version

Options:
  --config <file>     settings file (default: ./.env, then the per-user, then the machine-wide config.env)
  --new-token         replace the HTTP bearer token
  addrs               comma-separated and/or repeated flag: 0.0.0.0, 10.0.0.5:9000, ::, [::1]:9000

Install options:
  --system            for all users (needs admin/root); default is the current user
  --http [addrs], --https [addrs]
                      also start the server at startup in that mode
  --tls-cert F --tls-key F, --tls-names a,b
                      HTTPS certificate, or extra names for the self-signed one
  --add-to-claude, --no-claude
                      add (or don't) a stdio entry to Claude Desktop / Claude Code without asking
  --dry-run           print the startup registration instead of performing it
  uninstall --purge   also delete the settings folder (token, certificates, audit log)
";

/// `None` if the flag is absent, `Some(None)` if present without a value.
fn flag(args: &[String], name: &str) -> Option<Option<String>> {
    let i = args.iter().position(|a| a == name)?;
    Some(args.get(i + 1).filter(|v| !v.starts_with("--")).cloned())
}

/// Values of a flag that may be repeated (`--http a --http b`); `None` if absent.
fn flag_all(args: &[String], name: &str) -> Option<Vec<String>> {
    let mut found = None;
    for (i, a) in args.iter().enumerate() {
        if a == name {
            let v: &mut Vec<String> = found.get_or_insert_with(Vec::new);
            v.extend(args.get(i + 1).filter(|v| !v.starts_with("--")).cloned());
        }
    }
    found
}

/// Value of `--name <value>`, falling back to an environment variable.
fn setting(args: &[String], name: &str, var: &str) -> Result<Option<String>> {
    match flag(args, name) {
        Some(Some(v)) => Ok(Some(v)),
        Some(None) => anyhow::bail!("{name} needs a value"),
        None => Ok(std::env::var(var).ok().filter(|v| !v.is_empty())),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("meshcentral-mcp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    // ring lacks post-quantum key exchange (hence the deprecation), but the
    // alternative, aws-lc-rs, needs cmake and NASM to build on Windows.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    if args.get(1).map(String::as_str) == Some("update") {
        return update::run(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("install") {
        let a = &args[2..];
        return install::install(install::Options {
            system: a.iter().any(|x| x == "--system"),
            http: flag_all(a, "--http"),
            https: flag_all(a, "--https"),
            tls_cert: setting(a, "--tls-cert", "")?,
            tls_key: setting(a, "--tls-key", "")?,
            tls_names: setting(a, "--tls-names", "")?,
            add_to_claude: if a.iter().any(|x| x == "--add-to-claude") {
                Some(true)
            } else if a.iter().any(|x| x == "--no-claude") {
                Some(false)
            } else {
                None
            },
            dry_run: a.iter().any(|x| x == "--dry-run"),
        });
    }
    if args.get(1).map(String::as_str) == Some("uninstall") {
        let a = &args[2..];
        return install::uninstall(
            a.iter().any(|x| x == "--system"),
            a.iter().any(|x| x == "--purge"),
            a.iter().any(|x| x == "--dry-run"),
        );
    }
    if args.get(1).map(String::as_str) == Some("init") {
        let (file, created) = config::init()?;
        if created {
            println!(
                "Created {}. Fill in the MeshCentral settings, then run meshcentral-mcp.",
                file.display()
            );
        } else {
            println!("{} already exists; left unchanged.", file.display());
        }
        return Ok(());
    }

    let paths = config::load(setting(&args, "--config", "")?)?;
    update::spawn_startup_check();

    let cfg = Arc::new(Config {
        audit_path: paths
            .data(std::env::var("MESH_AUDIT_LOG").ok(), "audit.jsonl")
            .to_string_lossy()
            .into_owned(),
        sessions: Default::default(),
        // Open terminal sessions allowed at once; 0 = unlimited.
        max_terminals: match std::env::var("MESH_MAX_TERMINALS")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            Some(v) => v
                .trim()
                .parse()
                .context("MESH_MAX_TERMINALS must be a whole number (0 = unlimited)")?,
            None => 10,
        },
    });
    let fleet = Arc::new(Fleet::from_env()?);
    for i in fleet.instances.iter().filter(|i| i.mesh.insecure()) {
        eprintln!(
            "meshcentral-mcp: WARNING: TLS certificate verification is OFF for '{}' ({}); anyone able to intercept the connection can impersonate that server",
            i.name,
            i.mesh.server()
        );
    }
    // Remote-desktop connections are kept open between calls; close idle ones.
    let desktop_idle = match std::env::var("MESH_DESKTOP_IDLE_SECS")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(v) => v
            .trim()
            .parse()
            .context("MESH_DESKTOP_IDLE_SECS must be a whole number of seconds")?,
        None => 120,
    };
    server::spawn_desktop_reaper(
        cfg.sessions.clone(),
        std::time::Duration::from_secs(desktop_idle),
    );

    // Transport: MCP_TRANSPORT in the settings (stdio, http or https), or --http / --https.
    // Flags override the settings. The default is stdio.
    let flag_http = flag_all(&args, "--http");
    let flag_https = flag_all(&args, "--https");
    anyhow::ensure!(
        flag_http.is_none() || flag_https.is_none(),
        "use either --http or --https, not both"
    );
    let transport = if flag_https.is_some() {
        "https".to_string()
    } else if flag_http.is_some() {
        "http".to_string()
    } else {
        std::env::var("MCP_TRANSPORT")
            .unwrap_or_else(|_| "stdio".into())
            .to_ascii_lowercase()
    };
    if transport != "stdio" {
        anyhow::ensure!(
            transport == "http" || transport == "https",
            "MCP_TRANSPORT must be stdio, http or https"
        );
        let listen = flag_https
            .or(flag_http)
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("MCP_LISTEN").ok().map(|v| vec![v]))
            .unwrap_or_default();
        let addrs = http::parse_listen(&listen)?;
        eprintln!("meshcentral-mcp {}", env!("CARGO_PKG_VERSION"));
        if let Some(c) = &paths.config {
            eprintln!("meshcentral-mcp: settings from {}", c.display());
        }
        let opts = http::Options {
            default_addrs: listen.iter().all(|v| v.trim().is_empty()),
            addrs,
            tls: transport == "https",
            tls_cert: setting(&args, "--tls-cert", "MCP_TLS_CERT")?,
            tls_key: setting(&args, "--tls-key", "MCP_TLS_KEY")?,
            new_token: args.iter().any(|a| a == "--new-token"),
            token_file: paths.data(
                std::env::var("MCP_HTTP_TOKEN_FILE").ok(),
                "mcp-http-token.txt",
            ),
            tls_dir: paths.data(None, "mcp-tls"),
        };
        return http::serve(opts, fleet, cfg).await;
    }

    let svc = MeshServer::new(fleet, cfg)
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start MCP server on stdio")?;
    svc.waiting().await?;
    Ok(())
}

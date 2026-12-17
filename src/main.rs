mod audit;
mod config;
mod desktop;
mod details;
mod files;
mod fleet;
mod http;
mod mesh;
mod server;
mod terminal;
mod update;

use anyhow::{Context, Result};
use fleet::Fleet;
use rmcp::ServiceExt;
use server::{Config, MeshServer};
use std::sync::Arc;

const USAGE: &str = "\
meshcentral-mcp: MCP server for MeshCentral

Usage:
  meshcentral-mcp                      serve MCP over stdio (default)
  meshcentral-mcp --http [addr]        serve over HTTP  (default 0.0.0.0:8808)
  meshcentral-mcp --https [addr]       serve over HTTPS (--tls-cert/--tls-key, or a self-signed cert)
  meshcentral-mcp init                 create a settings file in the per-user config folder
  meshcentral-mcp update               install the latest signed release (--check: only report)
  meshcentral-mcp update --rollback    go back to the version before the last update
  meshcentral-mcp --version

Options:
  --config <file>     settings file (default: ./.env, then the per-user config.env)
  --new-token         replace the HTTP bearer token
";

/// `None` if the flag is absent, `Some(None)` if present without a value.
fn flag(args: &[String], name: &str) -> Option<Option<String>> {
    let i = args.iter().position(|a| a == name)?;
    Some(args.get(i + 1).filter(|v| !v.starts_with("--")).cloned())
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
    let flag_http = flag(&args, "--http");
    let flag_https = flag(&args, "--https");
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
            .flatten()
            .or_else(|| std::env::var("MCP_LISTEN").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "0.0.0.0:8808".into());
        eprintln!("meshcentral-mcp {}", env!("CARGO_PKG_VERSION"));
        if let Some(c) = &paths.config {
            eprintln!("meshcentral-mcp: settings from {}", c.display());
        }
        let opts = http::Options {
            addr: listen
                .parse()
                .with_context(|| format!("invalid listen address '{listen}'"))?,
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

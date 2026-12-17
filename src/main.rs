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
use config::Transport;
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
  meshcentral-mcp init                 create config.toml in the per-user config folder
  meshcentral-mcp install [options]    install this program (see below)
  meshcentral-mcp uninstall [--system] [--purge] [--dry-run]
  meshcentral-mcp update               install the latest signed release (--check: only report)
  meshcentral-mcp update --rollback    go back to the version before the last update
  meshcentral-mcp --version

Options:
  --config <file>     settings file (default: ./config.toml, then the per-user, then the machine-wide config.toml)
  --tls-cert F --tls-key F, --tls-names a,b
                      override [server] tls_cert, tls_key, tls_names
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

/// Value of `--name <value>`; an error if the flag is given without one.
fn opt(args: &[String], name: &str) -> Result<Option<String>> {
    match flag(args, name) {
        Some(Some(v)) => Ok(Some(v)),
        Some(None) => anyhow::bail!("{name} needs a value"),
        None => Ok(None),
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
        let a = &args[2..];
        let file = config::find(opt(a, "--config")?.as_deref())?;
        update::set_repo(&config::read_lenient(file.as_deref()).update.repo);
        return update::run(a);
    }
    if args.get(1).map(String::as_str) == Some("install") {
        let a = &args[2..];
        return install::install(install::Options {
            system: a.iter().any(|x| x == "--system"),
            http: flag_all(a, "--http"),
            https: flag_all(a, "--https"),
            tls_cert: opt(a, "--tls-cert")?,
            tls_key: opt(a, "--tls-key")?,
            tls_names: opt(a, "--tls-names")?,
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

    let (settings, paths) = config::load(opt(&args, "--config")?.as_deref())?;
    update::set_repo(&settings.update.repo);
    if settings.update.check {
        update::spawn_startup_check();
    }

    let cfg = Arc::new(Config {
        audit_path: paths
            .data(settings.audit.log.as_deref(), "audit.jsonl")
            .to_string_lossy()
            .into_owned(),
        sessions: Default::default(),
        max_terminals: settings.terminal.max_sessions,
    });
    let fleet = Arc::new(Fleet::new(&settings.instances));
    for i in fleet.instances.iter().filter(|i| i.mesh.insecure()) {
        eprintln!(
            "meshcentral-mcp: WARNING: TLS certificate verification is OFF for '{}' ({}); anyone able to intercept the connection can impersonate that server",
            i.name,
            i.mesh.server()
        );
    }
    // Remote-desktop connections are kept open between calls; close idle ones.
    server::spawn_desktop_reaper(
        cfg.sessions.clone(),
        std::time::Duration::from_secs(settings.desktop.idle_secs),
    );

    // Transport: [server] transport in the settings, or --http / --https, which
    // override it. The default is stdio.
    let flag_http = flag_all(&args, "--http");
    let flag_https = flag_all(&args, "--https");
    anyhow::ensure!(
        flag_http.is_none() || flag_https.is_none(),
        "use either --http or --https, not both"
    );
    let transport = if flag_https.is_some() {
        Transport::Https
    } else if flag_http.is_some() {
        Transport::Http
    } else {
        settings.server.transport
    };
    if transport != Transport::Stdio {
        let server = settings.server;
        let listen = flag_https
            .or(flag_http)
            .filter(|v| !v.is_empty())
            .unwrap_or(server.listen);
        let addrs = http::parse_listen(&listen)?;
        eprintln!("meshcentral-mcp {}", env!("CARGO_PKG_VERSION"));
        eprintln!("meshcentral-mcp: settings from {}", paths.config.display());
        // A certificate from the command line replaces the one in the settings;
        // relative paths in the settings are next to the settings file.
        let (cert_flag, key_flag) = (opt(&args, "--tls-cert")?, opt(&args, "--tls-key")?);
        let (tls_cert, tls_key) = if cert_flag.is_some() || key_flag.is_some() {
            (cert_flag, key_flag)
        } else {
            let p = |v: Option<String>| {
                v.map(|v| paths.data(Some(&v), "").to_string_lossy().into_owned())
            };
            (p(server.tls_cert), p(server.tls_key))
        };
        let opts = http::Options {
            default_addrs: listen.iter().all(|v| v.trim().is_empty()),
            addrs,
            tls: transport == Transport::Https,
            tls_cert,
            tls_key,
            tls_names: match opt(&args, "--tls-names")? {
                Some(n) => vec![n],
                None => server.tls_names,
            },
            new_token: args.iter().any(|a| a == "--new-token"),
            token_file: paths.data(server.token_file.as_deref(), "mcp-http-token.txt"),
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

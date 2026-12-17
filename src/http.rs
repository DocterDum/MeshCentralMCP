//! Streamable HTTP / HTTPS transport with a server-generated bearer token.

use crate::fleet::Fleet;
use crate::server::{Config, MeshServer};
use anyhow::{Context, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_PORT: u16 = 8808;

/// Parse listen addresses: comma/space separated entries such as `0.0.0.0`,
/// `10.0.0.5:9000`, `::`, `[::]`, `[::1]:9000`. A missing port is 8808. No
/// entries means all interfaces, IPv4 and IPv6.
pub fn parse_listen(entries: &[String]) -> Result<Vec<SocketAddr>> {
    let mut out = Vec::new();
    for e in entries
        .iter()
        .flat_map(|s| s.split([',', ' ']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let addr = if let Ok(a) = e.parse::<SocketAddr>() {
            a
        } else if let Ok(ip) = e
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(e)
            .parse::<IpAddr>()
        {
            SocketAddr::new(ip, DEFAULT_PORT)
        } else {
            anyhow::bail!(
                "invalid listen address '{e}' (use an IP address, optionally with :port)"
            );
        };
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    if out.is_empty() {
        out = vec![
            SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), DEFAULT_PORT),
            SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), DEFAULT_PORT),
        ];
    }
    Ok(out)
}

/// A listening socket. IPv6 sockets are IPv6-only, so `0.0.0.0` and `[::]` on
/// the same port can be bound side by side on every OS.
fn bind(addr: SocketAddr) -> Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    // Lets a restarted server rebind at once. (On Windows it would allow
    // another process to take over the port, so only on Unix.)
    #[cfg(unix)]
    s.set_reuse_address(true)?;
    s.bind(&addr.into())
        .with_context(|| format!("cannot listen on {addr}"))?;
    s.listen(1024)?;
    s.set_nonblocking(true)?;
    Ok(s.into())
}

/// This machine's host name, lower-cased.
pub fn host_name() -> Option<String> {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .or_else(|| {
                let out = std::process::Command::new("hostname").output().ok()?;
                String::from_utf8(out.stdout).ok()
            })
    }?;
    let name = name.trim().to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

pub struct Options {
    /// Listen addresses, from [`parse_listen`].
    pub addrs: Vec<SocketAddr>,
    /// The addresses are the default (all interfaces): binding one of them may
    /// fail (e.g. no IPv6) as long as another works.
    pub default_addrs: bool,
    pub tls: bool,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// Extra names for a self-signed certificate.
    pub tls_names: Vec<String>,
    pub new_token: bool,
    /// Where the bearer token is kept.
    pub token_file: PathBuf,
    /// Where a self-signed certificate is created when none is given.
    pub tls_dir: PathBuf,
}

/// Constant-time byte comparison, so the bearer check doesn't leak timing.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Identifies the token's origin (like `ghp_`), so it is recognisable in config
/// files and picked up by secret scanners.
const TOKEN_PREFIX: &str = "meshmcp_";

/// The token clients must present. Generated on first start (256 random bits)
/// and kept in a file so it survives restarts; `--new-token` replaces it.
fn load_or_create_token(path: &Path, new: bool) -> Result<String> {
    if !new && let Ok(t) = std::fs::read_to_string(path) {
        let t = t.trim().to_string();
        if t.starts_with(TOKEN_PREFIX) && t.len() >= TOKEN_PREFIX.len() + 32 {
            return Ok(t);
        }
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no secure random source: {e}"))?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let token = format!("{TOKEN_PREFIX}{hex}");
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, &token).with_context(|| format!("writing {}", path.display()))?;
    Ok(token)
}

/// Use the supplied certificate, or create (once) a self-signed one in `tls_dir`.
fn cert_paths(o: &Options) -> Result<(PathBuf, PathBuf)> {
    if let (Some(c), Some(k)) = (&o.tls_cert, &o.tls_key) {
        return Ok((c.into(), k.into()));
    }
    anyhow::ensure!(
        o.tls_cert.is_none() && o.tls_key.is_none(),
        "--tls-cert and --tls-key must be given together"
    );
    let (cert, key) = (o.tls_dir.join("cert.pem"), o.tls_dir.join("key.pem"));
    // The names the certificate was made for are kept alongside it; a change
    // (new host name, tls_names edited) makes a new certificate.
    let names_file = o.tls_dir.join("names.txt");
    let names = tls_names(host_name(), &o.tls_names);
    let names_text = names.join("\n");
    let same_names = std::fs::read_to_string(&names_file).is_ok_and(|t| t.trim() == names_text);
    if !cert.exists() || !key.exists() || !same_names {
        let ck = rcgen::generate_simple_self_signed(names.clone())
            .context("generating self-signed certificate")?;
        std::fs::create_dir_all(&o.tls_dir)?;
        std::fs::write(&cert, ck.cert.pem())?;
        std::fs::write(&key, ck.signing_key.serialize_pem())?;
        std::fs::write(&names_file, &names_text)?;
        eprintln!(
            "meshcentral-mcp: created a self-signed certificate for {} in {} (clients must trust it)",
            names.join(", "),
            o.tls_dir.display()
        );
    }
    Ok((cert, key))
}

/// Names for the self-signed certificate: loopback, the host name and the
/// `extra` names (each may be a comma-separated list), without duplicates.
fn tls_names(host: Option<String>, extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"]
        .into_iter()
        .map(String::from)
        .chain(host)
        .chain(
            extra
                .iter()
                .flat_map(|e| e.split(','))
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
        )
        .collect();
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    names
}

pub async fn serve(o: Options, fleet: Arc<Fleet>, cfg: Arc<Config>) -> Result<()> {
    use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};

    for a in o.addrs.iter().filter(|a| !o.tls && !a.ip().is_loopback()) {
        eprintln!(
            "meshcentral-mcp: warning: plain HTTP on {a} sends the bearer token unencrypted; \
             use https, a TLS reverse proxy, or a loopback address"
        );
    }

    let mut listeners = Vec::new();
    for &a in &o.addrs {
        match bind(a) {
            Ok(l) => listeners.push((a, l)),
            Err(e) if o.default_addrs => eprintln!("meshcentral-mcp: {e:#}"),
            Err(e) => return Err(e),
        }
    }
    anyhow::ensure!(!listeners.is_empty(), "could not listen on any address");

    let token = load_or_create_token(&o.token_file, o.new_token)?;
    let svc = StreamableHttpService::new(
        move || Ok(MeshServer::new(fleet.clone(), cfg.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let expected = format!("Bearer {token}");
    let app = axum::Router::new()
        .nest_service("/mcp", svc)
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let expected = expected.clone();
                async move {
                    let ok = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| ct_eq(v.as_bytes(), expected.as_bytes()));
                    if ok {
                        Ok(next.run(req).await)
                    } else {
                        Err::<Response, StatusCode>(StatusCode::UNAUTHORIZED)
                    }
                }
            },
        ));

    let scheme = if o.tls { "https" } else { "http" };
    for (a, _) in &listeners {
        eprintln!("meshcentral-mcp: serving Streamable HTTP on {scheme}://{a}/mcp");
    }
    eprintln!("meshcentral-mcp: bearer token: {token}");
    eprintln!(
        "meshcentral-mcp: (kept in {}; clients send \"Authorization: Bearer <token>\")",
        o.token_file.display()
    );

    if o.tls {
        let (cert, key) = cert_paths(&o)?;
        let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
            .await
            .with_context(|| {
                format!(
                    "loading TLS certificate {} / key {}",
                    cert.display(),
                    key.display()
                )
            })?;
        let mut servers = Vec::new();
        for (_, l) in listeners {
            let s = axum_server::from_tcp_rustls(l, config.clone())?;
            let app = app.clone();
            servers.push(tokio::spawn(async move {
                s.serve(app.into_make_service()).await
            }));
        }
        for r in futures_util::future::try_join_all(servers).await? {
            r?;
        }
    } else {
        let mut servers = Vec::new();
        for (_, l) in listeners {
            let l = tokio::net::TcpListener::from_std(l)?;
            servers.push(tokio::spawn(axum::serve(l, app.clone()).into_future()));
        }
        for r in futures_util::future::try_join_all(servers).await? {
            r?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addrs(s: &[&str]) -> Vec<String> {
        parse_listen(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
            .unwrap()
            .iter()
            .map(|a| a.to_string())
            .collect()
    }

    #[test]
    fn listen_addresses() {
        assert_eq!(addrs(&[]), ["0.0.0.0:8808", "[::]:8808"]);
        assert_eq!(addrs(&[" , "]), ["0.0.0.0:8808", "[::]:8808"]);
        assert_eq!(addrs(&["0.0.0.0"]), ["0.0.0.0:8808"]);
        assert_eq!(addrs(&["10.0.0.5:9000"]), ["10.0.0.5:9000"]);
        assert_eq!(addrs(&["::"]), ["[::]:8808"]);
        assert_eq!(addrs(&["[::]"]), ["[::]:8808"]);
        assert_eq!(addrs(&["[::1]:9000"]), ["[::1]:9000"]);
        assert_eq!(addrs(&["fe80::1"]), ["[fe80::1]:8808"]);
        assert_eq!(
            addrs(&["127.0.0.1, [::1]:9000", "::", "127.0.0.1:8808"]),
            ["127.0.0.1:8808", "[::1]:9000", "[::]:8808"]
        );
        for bad in ["localhost", "1.2.3.4:x", "[::1", "::1:99999", "1.2.3"] {
            assert!(parse_listen(&[bad.to_string()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn certificate_names() {
        assert_eq!(
            tls_names(
                Some("pc1".into()),
                &[" MCP.example.com, pc1,".into(), ",10.0.0.5".into()]
            ),
            [
                "localhost",
                "127.0.0.1",
                "::1",
                "pc1",
                "mcp.example.com",
                "10.0.0.5"
            ]
        );
        assert_eq!(tls_names(None, &[]), ["localhost", "127.0.0.1", "::1"]);
    }
}

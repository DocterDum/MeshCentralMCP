//! Self-update from GitHub Releases.
//!
//! Releases are built by `.github/workflows/release.yml`: one binary per platform
//! (`meshcentral-mcp-<target>[.exe]`), a `SHA256SUMS` file and `SHA256SUMS.sig`,
//! an Ed25519 signature of it made with a key that exists only as a repository
//! secret. An update is installed only if that signature verifies against the
//! public key built in here and the binary matches its checksum, so neither a
//! tampered download nor a compromised release page can install anything.
//!
//! The previous binary is kept next to the new one (`.old`) for `--rollback`.

use anyhow::{Context, Result, bail};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

/// Public half of the release signing key.
const PUBLIC_KEY_HEX: &str = "97225b17276ae84ae7b3fafb045404fc67ef8b566ae77b081a8cdf22035e1bb4";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `[update] repo` from the settings, set once at startup.
static REPO: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Use `repo` (`owner/name`) instead of the default for updates.
pub fn set_repo(repo: &str) {
    let repo = repo.trim();
    if !repo.is_empty() {
        let _ = REPO.set(repo.to_string());
    }
}

fn repo() -> &'static str {
    REPO.get()
        .map_or(crate::config::DEFAULT_REPO, String::as_str)
}

/// This platform's release asset name.
fn asset_name() -> String {
    format!(
        "meshcentral-mcp-{}{}",
        env!("TARGET"),
        if cfg!(windows) { ".exe" } else { "" }
    )
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.trim().trim_start_matches('v').split(['.', '-', '+']);
    Some((
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .user_agent(format!("meshcentral-mcp/{VERSION}"))
        .build()
        .into()
}

fn get(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut resp = agent
        .get(url)
        .call()
        .with_context(|| format!("downloading {url}"))?;
    resp.body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
        .with_context(|| format!("reading {url}"))
}

struct Release {
    tag: String,
    assets: Vec<(String, String)>,
}

impl Release {
    fn url(&self, name: &str) -> Result<&str> {
        self.assets
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, u)| u.as_str())
            .with_context(|| format!("release {} has no {name}", self.tag))
    }
}

/// The newest published release, or `None` if there are none yet.
fn latest(agent: &ureq::Agent) -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let mut resp = match agent
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(e) => return Err(e).context("asking GitHub for the latest release"),
    };
    let body = resp.body_mut().read_to_vec()?;
    let v: serde_json::Value = serde_json::from_slice(&body).context("parsing the release info")?;
    let tag = v["tag_name"]
        .as_str()
        .context("release has no tag")?
        .to_string();
    let assets = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            Some((
                a["name"].as_str()?.to_string(),
                a["browser_download_url"].as_str()?.to_string(),
            ))
        })
        .collect();
    Ok(Some(Release { tag, assets }))
}

/// Check `sums` against `sig` with the built-in key and return the expected
/// SHA-256 of `name`.
fn verified_checksum(sums: &[u8], sig: &[u8], name: &str) -> Result<String> {
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&PUBLIC_KEY_HEX[i * 2..i * 2 + 2], 16)?;
    }
    let key = VerifyingKey::from_bytes(&key).context("bad built-in public key")?;
    let sig: [u8; 64] = sig
        .try_into()
        .map_err(|_| anyhow::anyhow!("SHA256SUMS.sig is {} bytes, not 64", sig.len()))?;
    key.verify_strict(sums, &Signature::from_bytes(&sig))
        .map_err(|_| anyhow::anyhow!("SHA256SUMS signature does not verify: refusing to update"))?;
    let text = std::str::from_utf8(sums).context("SHA256SUMS is not text")?;
    text.lines()
        .filter_map(|l| l.split_once("  "))
        .find(|(_, file)| file.trim() == name)
        .map(|(sum, _)| sum.trim().to_ascii_lowercase())
        .with_context(|| format!("SHA256SUMS has no entry for {name}"))
}

/// The newer version available, if any. Used for the startup notice.
pub fn check() -> Result<Option<String>> {
    let Some(rel) = latest(&agent())? else {
        return Ok(None);
    };
    Ok(match (parse_version(&rel.tag), parse_version(VERSION)) {
        (Some(new), Some(cur)) if new > cur => Some(rel.tag),
        _ => None,
    })
}

/// In the background, say on stderr if a newer release exists (never on stdout,
/// which carries MCP in stdio mode). `[update] check = false` turns it off.
pub fn spawn_startup_check() {
    tokio::task::spawn_blocking(|| {
        if let Ok(Some(tag)) = check() {
            eprintln!(
                "meshcentral-mcp: version {tag} is available (this is {VERSION}); run `meshcentral-mcp update` to install it"
            );
        }
    });
}

fn exe_paths() -> Result<(PathBuf, PathBuf, PathBuf)> {
    let exe = std::env::current_exe().context("finding this program's path")?;
    let new = exe.with_extension("new");
    let old = exe.with_extension("old");
    Ok((exe, new, old))
}

/// `meshcentral-mcp update [--check] [--rollback]`.
pub fn run(args: &[String]) -> Result<()> {
    let (exe, new, old) = exe_paths()?;
    if args.iter().any(|a| a == "--rollback") {
        if !old.exists() {
            bail!(
                "no previous version to roll back to ({} is missing)",
                old.display()
            );
        }
        // Swap the current and previous binaries.
        let tmp = exe.with_extension("swap");
        std::fs::rename(&exe, &tmp).context("moving the current binary aside")?;
        if let Err(e) = std::fs::rename(&old, &exe) {
            let _ = std::fs::rename(&tmp, &exe);
            return Err(e).context("restoring the previous binary");
        }
        std::fs::rename(&tmp, &old).context("keeping the replaced binary as .old")?;
        println!("Rolled back. Restart the server and your MCP clients to use it.");
        return Ok(());
    }

    let agent = agent();
    let Some(rel) = latest(&agent)? else {
        println!("No releases have been published yet.");
        return Ok(());
    };
    let (new_v, cur_v) = (parse_version(&rel.tag), parse_version(VERSION));
    if !matches!((new_v, cur_v), (Some(n), Some(c)) if n > c) {
        println!("Up to date: {VERSION} (latest release is {}).", rel.tag);
        return Ok(());
    }
    if args.iter().any(|a| a == "--check") {
        println!(
            "{} is available (this is {VERSION}). Run `meshcentral-mcp update` to install it.",
            rel.tag
        );
        return Ok(());
    }

    let name = asset_name();
    println!("Downloading {} ({name})...", rel.tag);
    let sums = get(&agent, rel.url("SHA256SUMS")?)?;
    let sig = get(&agent, rel.url("SHA256SUMS.sig")?)?;
    let expected = verified_checksum(&sums, &sig, &name)?;
    let bin = get(&agent, rel.url(&name)?)?;
    let actual = hex(&Sha256::digest(&bin));
    if actual != expected {
        bail!("{name} does not match its signed checksum: refusing to update");
    }

    std::fs::write(&new, &bin).with_context(|| format!("writing {}", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    // A running program can be renamed (even on Windows), so swap it out.
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).context("moving the current binary aside")?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e).context("putting the new binary in place");
    }
    println!(
        "Updated {VERSION} -> {}. Restart the server and your MCP clients to use it (`meshcentral-mcp update --rollback` undoes this).",
        rel.tag
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert!(parse_version("v0.10.0") > parse_version("0.9.9"));
        assert_eq!(parse_version("1.2.3-beta"), Some((1, 2, 3)));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn a_bad_signature_is_rejected() {
        let sums = b"abc  meshcentral-mcp-x\n";
        assert!(verified_checksum(sums, &[0u8; 64], "meshcentral-mcp-x").is_err());
        assert!(verified_checksum(sums, &[0u8; 10], "meshcentral-mcp-x").is_err());
    }
}

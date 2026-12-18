# MeshCentralMCP

An MCP server that lets an AI assistant (Claude) troubleshoot devices managed by [MeshCentral](https://github.com/Ylianst/MeshCentral). Commands are approved one by one in the MCP client (for example Claude Code's tool prompt).

Written in Rust. Talks to MeshCentral over `wss://<server>/control.ashx`, the same channel its web UI uses, logged in with a login token. Nothing is exposed on customer PCs: they keep using their existing agent connection. One server process can serve several MeshCentral servers at once.

## Tools

| Tool | What it does |
|---|---|
| `mesh_list_groups` | List device groups and how many devices each has |
| `mesh_list_devices` | List devices with id, group, online status and OS. Filters: `group`, `name_contains`, `online_only`, `instance` |
| `mesh_device_details` | OS, agent, network adapters, BIOS, motherboard, CPU, GPU, RAM, storage and volumes, as on MeshCentral's Details tab (the server's stored copy, not a live read; BitLocker recovery keys are never included) |
| `mesh_run_command` | Run a command (`shell`: auto, cmd, powershell or sh) and return its output |
| `mesh_get_result` | Collect the output of a command that was still running when the wait ended |
| `mesh_terminal` | Interactive shell. `action`: `open`, `send`, `read`, `close`, `list` |
| `mesh_files` | Files on a device. `action`: `list`, `download`, `upload`, `delete`, `rename`, `mkdir` |
| `mesh_desktop` | See and control the screen. Runs a list of `steps`: `screenshot`, `click`, `move`, `drag`, `scroll`, `type`, `key`, `wait`, `clipboard_get`, `clipboard_set` |

Devices are addressed by their MeshCentral id (shown by `mesh_list_devices`), since names are not unique. The server sees whatever the MeshCentral account behind the login token can see. Every command, terminal input, file operation and desktop action is appended to the audit log (`audit.jsonl`).

### Commands

`mesh_run_command` waits up to `timeout_secs` (default 60) for output. If the command outlives the wait it returns a command id, and `mesh_get_result` collects the output later (`wait_secs` to wait for it). Pending ids are kept only while the server process runs and its MeshCentral connection stays up.

Timing out only stops the *wait*. MeshCentral can't cancel a `runcommands` request, so the process keeps running on the device. The agent also runs only one `runcommands` job at a time and silently drops any that arrive while it is busy, so a stuck job blocks every later command on that device until it exits or the agent restarts. Keep `timeout_secs` below the MCP client's own request timeout, split long jobs (Windows Update scans, DISM) into short steps, and use `mesh_terminal` for anything long-running or interactive. Waiting doesn't block other tool calls.

### Terminals

`mesh_terminal` opens a real shell through MeshCentral's relay tunnel, the same route as the web UI's terminal, and isn't affected by a busy `runcommands` slot, so it can also stop a runaway process.

- `open` (`device`, optional `shell`: powershell, cmd, sh or auto; `cols`, `rows`) returns a `session_id` and the first output.
- `send` types `input` (Enter added unless `enter: false`) and returns the output that follows. It returns once output has arrived and then been quiet for `idle_ms` (default 1500), or after `wait_secs` (default 30). Ctrl-C is `input: "\u0003"` with `enter: false`.
- `read` gets more output from a command still running. `close` ends the shell. `list` shows open sessions.

State (`cd`, variables) persists between calls. The server runs a terminal emulator (the `vt100` crate) and returns the plain text the screen showed: no escape codes, overwritten text resolved, progress bars at their final state. Each read returns what is new since the last one, prompt included. Up to 20,000 scrolled-off lines are kept per session.

Sessions are server-wide, not tied to an MCP client session (some clients open a fresh MCP session for every call). A session ends when it is closed, the shell exits, the device drops or the server stops. There is no idle timeout. At most `[terminal] max_sessions` (default 10, `0` = unlimited) can be open at once.

### Files

`mesh_files` uses MeshCentral's file tunnel. Paths are full device paths; on Windows, `list` with an empty path shows the drives. `download` saves to `save_to` on the machine running the MCP server, or returns the file as text without it (binary files need `save_to`). `upload` sends `local_path` (on the MCP server's machine) or text `content`, replacing any file at `path`. `delete` takes `recursive` for a folder with contents; `rename` takes `new_name` (same folder).

### Desktop

`mesh_desktop` uses MeshCentral's remote-desktop protocol (the web UI's Desktop tab). One call runs a list of steps, for example `[{"action":"click","x":100,"y":200},{"action":"type","text":"hello"},{"action":"screenshot"}]`; with no steps it takes a screenshot.

| Step | Options |
|---|---|
| `screenshot` | `region` = [x, y, width, height] crops at full resolution (for small text); `max_width` shrinks the image |
| `click` | `x`, `y`, `button` (left, right, middle), `double`, `hold_ms` |
| `move` | `x`, `y` (hover) |
| `drag` | `from`, `to` = [x, y], `button`, `duration_ms` (default 500) |
| `scroll` | `x`, `y`, `notches` (positive up, negative down) |
| `type` | `text` (newline = Enter, tab = Tab), `delay_ms` per character (default 10) |
| `key` | `key`: a key or combination such as `enter`, `f5`, `ctrl+c`, `ctrl+shift+esc`, `win+r`, `ctrl+alt+del` (the real secure sequence); `hold_ms` |
| `wait` | `ms` to pause before the next step |
| `clipboard_get` / `clipboard_set` | read the logged-in user's clipboard text, or set it to `text` |

Coordinates are screen pixels of the monitor shown. `display` picks it on multi-monitor devices: `0` = all monitors as one image, `1`-`N` = one monitor; the choice is remembered per device. The connection is kept open between calls, so a consent prompt (if the device group requires one) shows once; `wait_secs` (default 30) is how long to wait for the device to join. It is closed after `[desktop] idle_secs` (default 120) seconds without use.

IP-KVM devices (MeshCentral with IP-KVM support: Comet, PiKVM, BliKVM, JetKVM) work too. MeshCentral relays their H.264 video, which is decoded here with OpenH264 (compiled into the binary from source); a screenshot waits for the next keyframe and decodes until the picture is current, which takes up to a few seconds. They show a single display. If the device or the server refuses remote desktop (no video signal, a declined consent prompt, an IP-KVM that is not connected), the call fails with its message instead of waiting.

## Setup

1. In MeshCentral, create a login token (My Account).
2. Install it (below), or download the binary from [Releases](https://github.com/DocterDum/MeshCentralMCP/releases), or build it with `cargo build --release` (needs Rust and a C++ compiler: on Windows the MSVC Build Tools; NASM, if installed, makes the H.264 decoder faster on x86).
3. Fill in `config.toml`, the settings file that `install` (or `meshcentral-mcp init`) created in the per-user config folder. In a checkout you can instead copy `config.example.toml` to `config.toml`.

### Install

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.ps1 | iex
# with options:
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.ps1))) --add-to-claude
```

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.sh | sh
# with options:
curl -fsSL https://raw.githubusercontent.com/DocterDum/MeshCentralMCP/master/install.sh | sh -s -- --add-to-claude
```

The scripts download the latest release binary for the platform and `SHA256SUMS`, check the binary's SHA-256, run `meshcentral-mcp install` with the options given, and delete the download. (They check the checksum only; `meshcentral-mcp update` additionally verifies the release signature.) You can also run `meshcentral-mcp install` from any downloaded or built binary:

```
meshcentral-mcp install [--system] [--http [addrs] | --https [addrs]] [--tls-cert F --tls-key F]
                        [--tls-names a,b] [--add-to-claude | --no-claude] [--dry-run]
```

- Copies the program to `%LOCALAPPDATA%\Programs\meshcentral-mcp` (Windows) or `~/.local/share/meshcentral-mcp` (Linux/macOS). With `--system`, for all users: `%ProgramFiles%\meshcentral-mcp` or `/opt/meshcentral-mcp`; run it as administrator / with sudo.
- Creates the settings file if there is none: the per-user `config.toml` (see Settings), or with `--system` the machine-wide `%ProgramData%\meshcentral-mcp\config.toml` or `/etc/meshcentral-mcp/config.toml`, readable only by administrators/root.
- `--http` / `--https` also start the server at startup in that mode. Addresses given are written to `listen` in its `[server]` table, `--tls-cert`/`--tls-key` to `tls_cert`/`tls_key` (as absolute paths), `--tls-names` to `tls_names` (comments and other settings are kept); the startup entry runs `meshcentral-mcp --http|--https --config <settings file>`:
  - Windows: a scheduled task. Per user, `meshcentral-mcp-<user>`, at logon of that user (it runs in the user's session, with a console window); with `--system`, `meshcentral-mcp`, at boot as SYSTEM.
  - Linux: a systemd unit, `~/.config/systemd/user/meshcentral-mcp.service` (runs while you are logged in; `loginctl enable-linger` starts it at boot) or with `--system` `/etc/systemd/system/meshcentral-mcp.service` (as root). Logs: `journalctl [--user] -u meshcentral-mcp`.
  - macOS: a launchd job, `~/Library/LaunchAgents/io.github.docterdum.meshcentral-mcp.plist` or with `--system` in `/Library/LaunchDaemons`. Log: `server.log` next to the settings.
  - `--dry-run` prints the task/unit and the commands instead of registering them (everything else is done).
- Offers to add a stdio entry, `"meshcentral": {"command": "<installed program>"}`, to the Claude Desktop config (every location in the table under Connecting a client) and Claude Code's `~/.claude.json`. `--add-to-claude` / `--no-claude` answer without asking. Only existing files are edited, a `.bak` copy is written first, and an existing `meshcentral` entry is left alone. With `--http`/`--https` nothing is added; it prints the URL and where the bearer token is kept instead (see Connecting a client).

Installing again updates the copy in place (the previous one is kept as `.old`).

```
meshcentral-mcp uninstall [--system] [--purge] [--dry-run]
```

Removes the startup task/unit, the program folder and any top-level `meshcentral` entry in the Claude configs above (backing them up to `.bak` first). Settings and data (token, certificates, audit log) are kept unless `--purge`, which deletes the settings folder too. On Windows, when run from the installed copy, the folder is removed a few seconds after the command ends.

### Settings

All settings live in one TOML file, `config.toml`. Environment variables are not read. The file used is the first one found of:

1. `--config <file>`
2. `config.toml` in the working directory (running from a checkout)
3. `config.toml` in the per-user config folder: `%APPDATA%\meshcentral-mcp` on Windows, `~/Library/Application Support/meshcentral-mcp` on macOS, `$XDG_CONFIG_HOME/meshcentral-mcp` (default `~/.config/meshcentral-mcp`) on Linux
4. `config.toml` in the machine-wide folder (`install --system`): `%ProgramData%\meshcentral-mcp` on Windows, `/etc/meshcentral-mcp` on Linux and macOS

Data files (audit log, HTTP token, `mcp-tls/`) live next to the settings file, and relative paths in it (`token_file`, `tls_cert`, `tls_key`, `log`) are resolved from there. Unknown keys and tables are an error, so a typo is reported (with the file, line and key) instead of being ignored. Command-line flags (`--http`, `--https`, `--tls-cert`, `--tls-key`, `--tls-names`, `--new-token`) override the file.

Everything except one `[instances.<name>]` table is optional; from `[server]` on, the values shown are the defaults (`config.example.toml` has the same with comments):

```toml
# One table per MeshCentral server (at least one), with a login token from My Account.
[instances.acme]
url = "https://mesh.acme.example"
token_user = "~t:xxxxxxxxxxxxxxxx"
token_pass = "xxxxxxxxxxxxxxxxxxxx"
tls_insecure = false             # true skips certificate verification (lab servers only, see below)

[instances.lab]
url = "https://172.25.169.69:4443"
token_user = "~t:xxxxxxxxxxxxxxxx"
token_pass = "xxxxxxxxxxxxxxxxxxxx"
tls_insecure = true

[server]
transport = "stdio"              # stdio, http or https
listen = []                      # HTTP/HTTPS addresses; empty = all IPv4 and IPv6, port 8808
# tls_cert = "fullchain.pem"     # HTTPS certificate and private key (PEM); unset = self-signed
# tls_key = "privkey.pem"
tls_names = []                   # extra host names/IPs for the self-signed certificate
token_file = "mcp-http-token.txt"  # where the HTTP bearer token is stored

[audit]
log = "audit.jsonl"              # JSONL log of every command and action

[terminal]
max_sessions = 10                # open terminal sessions allowed at once (0 = unlimited)

[desktop]
idle_secs = 120                  # close an unused remote-desktop connection after this long

[update]
check = true                     # say on stderr when a newer release exists
repo = "DocterDum/MeshCentralMCP"  # GitHub repository updates come from
```

### Several MeshCentral servers

Each `[instances.<name>]` table is one server. The name is used exactly as written; it can't contain `:`, and names that differ only in case are rejected. Quote names with spaces or dots: `[instances."home lab"]`.

With a single instance nothing changes in the tools. With several, listings show an `instance` column and accept an `instance` filter. Devices are still addressed by id alone: the server remembers which instance each id came from. To force one, prefix the id: `acme:node//...`. Command ids from `mesh_run_command` carry the instance too (e.g. `acme:run2`). If one server is down, the others still answer.
### Self-signed MeshCentral servers

By default the MeshCentral server's certificate must be trusted by the system and match its host name. For a lab server with a self-signed certificate (such as the one MeshCentral makes for itself), `tls_insecure = true` in its `[instances.<name>]` table turns certificate verification off for that server only. It covers every connection to that server: the control channel and the terminal, file and desktop tunnels. The connection is still encrypted, but nothing checks that it goes to the real server, so anyone who can intercept the traffic can impersonate it and receive the login token and everything sent to devices. Use it only for lab or test servers, never across networks you don't trust. A warning is printed on stderr at startup for each server with verification off.

## Connecting a client

Stdio mode (the default) means the client starts the server itself as a local process. HTTP/HTTPS mode means you run the server and the client connects to its URL.

`meshcentral-mcp install --add-to-claude` adds the stdio entries below for you. A client that starts the server from another folder won't see a `config.toml` in the repo. Use `meshcentral-mcp init` (the per-user file is found from anywhere) or pass `--config` (examples below).

### Claude Desktop, stdio

Edit the config file (Claude Desktop: Settings → Developer → Edit Config):

| OS | File |
|---|---|
| Windows (standard installer) | `%APPDATA%\Claude\claude_desktop_config.json` |
| Windows (Microsoft Store / MSIX install) | `%LOCALAPPDATA%\Claude-Data\<package id>\claude_desktop_config.json`, for example `C:\Users\you\AppData\Local\Claude-Data\claude_pzs8sxrjxfjjc\claude_desktop_config.json` |
| macOS | `~/Library/Application Support/Claude/claude_desktop_config.json` |

If the file isn't where you expect, use the **Edit Config** button, which opens the right one for your install.

```json
{
  "mcpServers": {
    "meshcentral": {
      "command": "C:\\path\\to\\meshcentral-mcp.exe"
    }
  }
}
```

That uses the per-user `config.toml`. To use another settings file, pass it with `--config`:

```json
{
  "mcpServers": {
    "meshcentral": {
      "command": "C:\\path\\to\\meshcentral-mcp.exe",
      "args": ["--config", "C:\\path\\to\\config.toml"]
    }
  }
}
```

Use absolute paths and double backslashes on Windows. Fully quit and restart Claude Desktop after editing. MCP logs are in `%APPDATA%\Claude\logs` (`mcp.log` and `mcp-server-meshcentral.log`).

### Claude Code, stdio

```
claude mcp add meshcentral --scope user -- C:\path\to\meshcentral-mcp.exe
```

`--scope user` makes it available in every project and stores it in `~/.claude.json`. Omit it for the current project only, or use `--scope project` to write a shared `.mcp.json`. To use a settings file other than the default, add it after the program: `... -- C:\path\to\meshcentral-mcp.exe --config C:\path\to\config.toml`.

### Claude Code, HTTP or HTTPS

Start the server in HTTP or HTTPS mode first (see below), then:

```
claude mcp add meshcentral --scope user --transport http https://your-host:8808/mcp --header "Authorization: Bearer meshmcp_..."
```

Use your server's address and the bearer token it prints at startup. For plain HTTP use an `http://` URL. The same entry in a `.mcp.json` or `~/.claude.json` looks like:

```json
{
  "mcpServers": {
    "meshcentral": {
      "type": "http",
      "url": "https://your-host:8808/mcp",
      "headers": { "Authorization": "Bearer meshmcp_..." }
    }
  }
}
```

With a self-signed certificate the client has to be told to trust it, otherwise the connection fails with a TLS error.

### Claude Desktop and claude.ai, HTTP or HTTPS

Not verified. Their remote connectors are expected to use OAuth rather than a static bearer token, in which case they can't connect until OAuth 2.1 is implemented (see the to-do).

## HTTP and HTTPS

Configure it in the settings file:

```toml
[server]
transport = "https"              # stdio (default), http or https
listen = ["127.0.0.1", "[::1]"]  # optional; default is all interfaces, IPv4 and IPv6, port 8808
tls_cert = "/path/fullchain.pem" # https only
tls_key = "/path/privkey.pem"
```

Then run `meshcentral-mcp`. Command-line flags override the settings: `--http [addrs]`, `--https [addrs]`, `--tls-cert`, `--tls-key`, `--tls-names`.

**Listen addresses** go in `[server] listen` as a list (`["127.0.0.1", "[::1]"]`), or after `--http`/`--https` as a comma-separated list, and the flag can be repeated (`--https 10.0.0.5 --https [::1]:9000`). Each entry is an IPv4 or IPv6 address with an optional port (default 8808): `0.0.0.0`, `10.0.0.5:9000`, `::`, `[::]`, `[::1]:9000`. IPv4-only, IPv6-only and mixed lists all work. With no address the server listens on all interfaces, IPv4 and IPv6 (`0.0.0.0:8808` and `[::]:8808`, the IPv6 socket set to IPv6-only, so it behaves the same on Windows, Linux and macOS), so it accepts remote connections unless you give loopback addresses (`127.0.0.1,[::1]`).

It serves Streamable HTTP on `/mcp`. Clients must send `Authorization: Bearer <token>`. At startup the server prints its version, the settings file it loaded, the URL, and the bearer token (on stderr).

- **Token:** generated on first start (256 random bits, prefixed `meshmcp_`) and stored in `mcp-http-token.txt` (`[server] token_file` to move it). `--new-token` replaces it.
- **HTTPS:** TLS needs the certificate (public, sent to clients) and its private key. Without them, a self-signed certificate is created in `mcp-tls/` for `localhost`, `127.0.0.1`, `::1`, this machine's host name and any names in `[server] tls_names` (`install --tls-names` sets it). If that set of names changes, a new certificate is made; clients must trust it.
- **Plain HTTP** on a non-loopback address works but prints a warning for each such address, since the token crosses the network unencrypted.
- All callers share the configured MeshCentral logins.

A static bearer token is a stopgap, not real authentication; see the to-do.

## Updating

```
meshcentral-mcp update             # install the latest release
meshcentral-mcp update --check     # only report whether one is available
meshcentral-mcp update --rollback  # go back to the version before the last update
```

The server also checks for a newer release at startup and, if there is one, says so on stderr (never stdout, which carries MCP in stdio mode). `[update] check = false` turns that off.

Updates are signed. Each release has a `SHA256SUMS` file and `SHA256SUMS.sig`, an Ed25519 signature of it made with a key that exists only as a repository secret; the matching public key is built into the binary. `update` installs a release only if the signature verifies and the downloaded binary matches its checksum, so a tampered download or an edited release page can't install anything. The previous binary is kept next to the new one as `.old` for `--rollback`. Restart the server and your MCP clients afterwards.

## Releasing

1. Bump `version` in `Cargo.toml` and commit.
2. Once per repository: add the secret `RELEASE_SIGNING_KEY` (Settings → Secrets and variables → Actions) containing the PEM private key whose public half is `PUBLIC_KEY_HEX` in `src/update.rs`. Keep the key file out of git.
3. Push a tag matching the version: `git tag v0.3.1 && git push origin v0.3.1`.

`.github/workflows/release.yml` checks that the tag matches `Cargo.toml`, builds Windows x64, Linux x64 and arm64, and macOS x64 and arm64, writes and signs `SHA256SUMS`, and publishes the GitHub release. It refuses to publish if the signing key is missing.

## CI

`.github/workflows/ci.yml` runs on pushes to `master` and on pull requests: build and `cargo test --locked` on Linux and Windows, plus `cargo fmt --check` and `cargo clippy --locked --all-targets -- -D warnings`. Windows builds link the C runtime statically (`.cargo/config.toml`), so the binary runs without the Visual C++ redistributable.

## To-do

- **OAuth 2.1 for the HTTP transport.** The MCP specification expects OAuth 2.1 (authorization code with PKCE, protected-resource and authorization-server metadata, dynamic client registration) for remote servers, and it is what remote connectors in Claude clients use. Planned: replace the static bearer token with it, ideally passing sign-in through to MeshCentral so each caller acts as their own MeshCentral user instead of sharing one login.
- **Test the other shells.** PowerShell (`mesh_run_command` and `mesh_terminal`) and `cmd` (terminal) are verified live on Windows. `sh` and macOS/Linux devices still need testing.

## License

[AGPL-3.0](LICENSE)

H.264 decoding uses [OpenH264](https://github.com/cisco/openh264) (BSD-2-Clause) through the [openh264](https://crates.io/crates/openh264) crate, compiled from source into the binary. Cisco's prebuilt OpenH264 binary, which comes with Cisco's patent license, is not used, so H.264 is not covered by that license. H.264 is subject to patents (licensed through Via LA, formerly MPEG LA); obtaining any license required where you build, distribute or use this software is your responsibility.

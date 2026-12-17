# MeshCentralMCP

An MCP server that lets an AI assistant (Claude) troubleshoot devices managed by [MeshCentral](https://github.com/Ylianst/MeshCentral). Commands are approved one by one in the MCP client (for example Claude Code's tool prompt).

Written in Rust. Talks to MeshCentral over `wss://<server>/control.ashx`, the same channel its web UI uses, logged in with a login token. Nothing is exposed on customer PCs: they keep using their existing agent connection.

## Tools

| Tool | What it does |
|---|---|
| `mesh_list_groups` | List device groups |
| `mesh_list_devices` | List devices (filter by group, name, online) |
| `mesh_run_command` | Run a CMD / PowerShell / shell command on a device (by id) and return its output |
| `mesh_get_result` | Collect the output of a command that was still running when the wait ended |
| `mesh_terminal_open` | Open an interactive terminal (PowerShell, cmd or sh) on a device; returns a session id |
| `mesh_terminal_send` | Type into a session and return the output that follows, raw, prompt included |
| `mesh_terminal_read` | Read more output from a session (a command still running) |
| `mesh_terminal_close` | Close a session |
| `mesh_terminal_list` | List open sessions |
| `mesh_device_details` | OS, agent, network adapters, BIOS, motherboard, CPU, GPU, RAM, storage and volumes, as on MeshCentral's Details tab (the server's stored copy, not a live read; BitLocker recovery keys are never included) |
| `mesh_file_download` | Download a file from a device: saved to a path on the machine running the MCP server (`save_to`), or returned as text |
| `mesh_file_upload` | Upload a file to a device (`local_path` on the MCP server's machine, or text `content`), replacing any file at that path |
| `mesh_screenshot` | Screenshot of the device's screen, over MeshCentral's remote-desktop channel |
| `mesh_click` | Click or double-click at screen pixel coordinates (left, right or middle button) |
| `mesh_type` | Type text, with an optional per-character delay (newline = Enter, tab = Tab) |
| `mesh_key` | Press a key, optionally with ctrl / alt / shift / win held |

The screen tools use MeshCentral's remote-desktop protocol (the web UI's Desktop tab) and open a fresh tunnel on each call. If the device group requires the user's consent for remote desktop, the person at the PC has to accept each time (`wait_secs`, default 30, is how long to wait). Click coordinates are in the screenshot's pixels, which are the device's real screen pixels. Only the primary display is captured.

### Terminals

The terminal tools open a real shell through MeshCentral's relay tunnel, the same route as the web UI's terminal. State (`cd`, variables) persists between calls. A console sends drawing instructions (cursor moves, overwrites, colours), not plain text, so the server runs a terminal emulator (the `vt100` crate, doing the job xterm.js does in the web UI) and returns the plain text of what the screen showed: no escape codes, overwritten text resolved, progress bars at their final state. Each read returns what is new since the last one: lines that scrolled off, plus the screen from its first changed line, prompt included. Claude decides a command is finished when the prompt returns. `mesh_terminal_send` returns once output has arrived and then been quiet for `idle_ms` (default 1500), or after `wait_secs` (default 30); use `mesh_terminal_read` for a job that is still going. Ctrl-C is `input: ""` with `enter: false`. Up to 20,000 scrolled-off lines are kept per session.

Unlike `mesh_run_command`, terminals don't use the agent's `runcommands` slot. The agent runs only one `runcommands` job at a time and silently drops any that arrive while it is busy, so a stuck job there blocks every later command on that device until it exits or the agent restarts. A terminal is not affected, and a runaway process can be stopped from it.

Sessions are server-wide, not tied to an MCP client session (some clients open a fresh MCP session for every tool call, which would otherwise kill them). A session ends when `mesh_terminal_close` is called, when the shell exits, when the device drops, or when the server stops. There is no idle timeout; `mesh_terminal_list` shows what is open. At most `MESH_MAX_TERMINALS` (default 10, `0` = unlimited) can be open at once. Every open, input and close is written to the audit log.

The server sees whatever the MeshCentral account behind the login token can see. Every command is appended to `audit.jsonl`. Devices are addressed by their MeshCentral id (shown by `mesh_list_devices`), since names are not unique. If a command outlives its wait (default 60s), `mesh_run_command` returns a command id and the output can be collected later with `mesh_get_result`; pending ids are kept only while the server process is running.

For anything long-running or interactive, prefer the terminal tools (below). Waiting for a command doesn't block other tool calls: they share one MeshCentral connection, but replies are routed by id. Timing out only stops the *wait*. MeshCentral has no way to cancel a `runcommands` request, so the process keeps running on the device. Keep `timeout_secs` below the MCP client's own request timeout, split long jobs (Windows Update scans, DISM) into short steps, and kill a runaway process with a follow-up command if needed. If the connection to MeshCentral drops, pending ids are lost.

## Setup

1. In MeshCentral, create a login token (My Account).
2. Copy `.env.example` to `.env` and fill it in.
3. Build: `cargo build --release` (needs Rust and, on Windows, the MSVC Build Tools).

## Connecting a client

Stdio mode (the default) means the client starts the server itself as a local process. HTTP/HTTPS mode means you run the server and the client connects to its URL.

The server reads `.env` from its **working directory**, so a client that launches it from elsewhere won't find your settings. Either start it from the repo folder, or set the variables in the client's `env` block instead (examples below).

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
      "command": "C:\\path\\to\\MeshCentralMCP\\target\\release\\meshcentral-mcp.exe",
      "env": {
        "MESH_SERVER_URL": "https://mesh.example.com",
        "MESH_TOKEN_USER": "~t:xxxxxxxxxxxxxxxx",
        "MESH_TOKEN_PASS": "xxxxxxxxxxxxxxxxxxxx"
      }
    }
  }
}
```

Use absolute paths and double backslashes on Windows. Fully quit and restart Claude Desktop after editing. MCP logs are in `%APPDATA%\Claude\logs` (`mcp.log` and `mcp-server-meshcentral.log`).

### Claude Code, stdio

```
claude mcp add meshcentral --scope user -- C:\path\to\MeshCentralMCP\target\release\meshcentral-mcp.exe
```

`--scope user` makes it available in every project and stores it in `~/.claude.json`. Omit it for the current project only, or use `--scope project` to write a shared `.mcp.json`. Add `--env MESH_SERVER_URL=... --env MESH_TOKEN_USER=... --env MESH_TOKEN_PASS=...` if the server won't be started from the repo folder.

### Claude Code, HTTP or HTTPS

Start the server in HTTP or HTTPS mode first (see below), then:

```
claude mcp add meshcentral --scope user --transport http https://your-host:8808/mcp --header "Authorization: Bearer meshmcp_..."
```

Use your server's address and the token from `mcp-http-token.txt`. For plain HTTP use an `http://` URL. The same entry in a `.mcp.json` or `~/.claude.json` looks like:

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

### Streamable HTTP and HTTPS

Configure it in `.env` (see `.env.example`):

```
MCP_TRANSPORT=https              # stdio (default), http or https
MCP_LISTEN=0.0.0.0:8808          # default; all interfaces. Use 127.0.0.1:8808 for local only
MCP_TLS_CERT=/path/fullchain.pem # https only
MCP_TLS_KEY=/path/privkey.pem
```

Then run `meshcentral-mcp`. Command-line flags override `.env`: `--http [addr]`, `--https [addr]`, `--tls-cert`, `--tls-key`. The address is optional and defaults to `0.0.0.0:8808`, so the server accepts remote connections unless you bind to `127.0.0.1`.

It serves `/mcp`. Clients must send `Authorization: Bearer <token>`.

- **Token:** generated by the server on first start (256 random bits, prefixed `meshmcp_`) and stored in `mcp-http-token.txt` (`MCP_HTTP_TOKEN_FILE` to move it). `--new-token` replaces it.
- **HTTPS:** TLS needs the certificate (public, sent to clients) and its private key; the key alone can't produce the certificate. Without either, a self-signed certificate is created in `mcp-tls/` (add host names with `MCP_TLS_NAMES`); clients must trust it.
- **Plain HTTP** on a non-loopback address works but prints a warning, since the token crosses the network unencrypted.
- The HTTP modes share one MeshCentral login for all callers.

A static bearer token is a stopgap, not real authentication; see the to-do below.

## To-do

- **OAuth 2.1 for the HTTP transport.** The MCP specification expects OAuth 2.1 (authorization code with PKCE, protected-resource and authorization-server metadata, dynamic client registration) for remote servers, and it is what remote connectors in Claude clients use. Planned: replace the static bearer token with it, ideally passing sign-in through to MeshCentral so each caller acts as their own MeshCentral user instead of sharing one login.
- **Test the other shells.** PowerShell (`mesh_run_command` and the terminal tools) and `cmd` (terminal) are verified live on Windows. `sh` and macOS/Linux devices still need testing.
- File transfer and remote-desktop screenshots.

## Status

Working and tested against a live MeshCentral server: login, device listing, command execution with output, collecting the output of commands that outlive the wait, and the stdio, HTTP and HTTPS transports.

## License

[AGPL-3.0](LICENSE)

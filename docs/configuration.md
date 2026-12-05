# Installation and configuration

English · [简体中文](zh-CN/configuration.md)

## Requirements

The remote machine needs:

- Claude Code 2.1.319 or later, and a POSIX shell;
- sshd, which also has to allow TCP forwarding (`AllowTcpForwarding`, on by default) for the
  [browser](usage.md#browsing-through-the-remote-machine) that goes online through it;
- `sshfs`, to mount the project: the `sshfs` package (FUSE 3) on Linux, or sshfs from
  [macFUSE](https://macfuse.github.io) or [FUSE-T](https://www.fuse-t.org) on macOS;
- a sandbox, because claude always runs in one: bubblewrap (`bwrap`) on Linux, the built-in
  `sandbox-exec` on macOS;
- `pgrep`, to watch each mount's server: procps on Linux, built in on macOS.

claudette installs none of these. A session that finds one missing stops and names it, and
`claudette +doctor` says what each missing one is for. On first use, claudette copies itself to
`~/.claudette/bin` on the remote machine (see [design](design.md#the-helper)).

The local machine needs ssh that reaches the remote machine. Put keys, users and ports in
`~/.ssh/config`, and keep a key with a passphrase in an agent. ssh may ask for something only on the
first connection of a run started in a terminal, so password login works there and nowhere else.
Every reconnect, and every run without a terminal (a [host](hosts.md), a script, a daemon), adds
`BatchMode=yes` and fails at once if ssh would ask. Run `ssh mini` once in a terminal to accept the
host key, then check with `ssh -o BatchMode=yes mini true`.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/oshinop/claudette/main/scripts/install.sh | CLAUDETTE_HOST=mini sh
```

The script downloads every platform's build from the latest GitHub release, checks them against the
release's `SHA256SUMS`, puts them in `~/.local/share/claudette` and links `~/.local/bin/claudette` to
the local machine's build. claudette copies the remote machine's build from beside its own, so a
local Mac driving a Linux machine uses `claudette-linux-arm64` or `-x64` from that folder.
`CLAUDETTE_VERSION` picks a release (`v0.1.0`), `CLAUDETTE_DOWNLOAD_URL` names a mirror that holds
one release's files, and `CLAUDETTE_BIN_DIR` and `CLAUDETTE_LIB_DIR` change the folders.

If `~/.config/claudette/config.toml` doesn't exist yet, the script writes into it every
[setting](#configure) you give as a variable, such as `CLAUDETTE_HOST` or `CLAUDETTE_DETACH_TIMEOUT`;
it leaves an existing file alone. Put the variables on `sh`, after the pipe, because variables on
`curl` never reach the script. In a terminal, the script then asks the [setup](#configure)
questions that are still unanswered.

### Update

```sh
claudette +update            # the latest release
claudette +update 0.1.0      # a given one, older too
```

`+update` downloads every platform's build of the release and checks them against its `SHA256SUMS`
before installing them. It works for an install the script made (builds named
`claudette-<platform>`). With `CLAUDETTE_DOWNLOAD_URL` set, it installs the mirror's release and
takes no version. Running the install script again does the same. In a terminal, the new release
then asks the setup questions it added, if any are unanswered.

Sessions already running finish on the build they started with. The remote machine gets the new
build on its next session (see [design](design.md#the-helper)).

In a terminal, claudette's own commands other than `+update` end with a line when a newer release
is out. Each asks GitHub and waits at most 2 seconds for the answer. `claude` sessions and scripts
never ask.

To build instead, you need Rust through rustup, zig and cargo-zigbuild (see
[development](testing.md#development)):

```sh
scripts/build.sh     # dist/claudette-{darwin-arm64,darwin-x64,linux-arm64,linux-x64}
```

The macOS builds need a Mac. Keep the builds together in one folder, as the install script does.

To make it your `claude`, link it under that name in a folder that comes before any other `claude`
on `PATH`. claudette follows the link to find its other builds. It never runs a local `claude`, so
the local machine can do without Claude Code. If Claude Code's native install is on the local
machine too, put the link in an earlier folder: its updater rewrites `~/.local/bin/claude`.

```sh
ln -s ~/.local/bin/claudette ~/bin/claude
```

## Configure

Settings live in `~/.config/claudette/config.toml`. Two of them are yours to choose: `host`, the
remote machine, and `browser`, where its links open. `claudette +setup` asks for both, and a session
you start in a terminal asks for whichever you haven't chosen yet. The other settings are optional:

```toml
host = "mini"                                  # the remote machine's address
browser = "managed"                            # where the remote machine's links open
# ssh = ["ssh", "-o", "ProxyJump=bastion"]     # instead of the default ssh, which shares one connection
# detach_timeout = "30m"
# forward_env = ["AWS_REGION", "AWS_PROFILE"]
# forward_claude_env = false
# log = "/tmp/claudette.log"
# prefix = "::"
```

Then run `claudette +doctor`. Any setting can also come from a `CLAUDETTE_` variable named after
the key in capitals, such as `CLAUDETTE_HOST` or `CLAUDETTE_DETACH_TIMEOUT`. A variable wins over the
file, which helps for one shell or for one provider in a [host](hosts.md) such as T3 Code. It takes
the same values as a string: words separated by spaces for `ssh`, by commas for `forward_env`, and
`1` or `0` for `forward_claude_env`. claudette refuses a key in the file that it doesn't know. Its
own commands and messages follow your system language (`LC_ALL`, `LC_MESSAGES` or `LANG`) and come
in English and Simplified Chinese.

| Setting | Meaning |
|---|---|
| `host` | the remote machine's address: a host name or IP address, `user@host`, an `ssh://user@host:port` URL, or an alias from `~/.ssh/config`. A URL carries no key or other options; those go in `~/.ssh/config` or the `ssh` setting. |
| `browser` | which browser goes online through the remote machine, for `+browser` and for the links the remote machine opens (see [browsing](usage.md#browsing-through-the-remote-machine)): `"managed"`, claudette's managed browser, which shows websites an everyday computer with its own fingerprint for each remote machine; `"installed"`, your default browser in a profile of its own for each remote machine; or `"none"`, leaving links to the remote machine, as happens without the setting. `claudette +setup` downloads the managed browser when you choose it; if you set `"managed"` by hand, run `+setup` once too. |
| `ssh` | ssh command and options, as a list or a string. By default, sessions share one connection, kept open for 10 minutes (`ControlMaster`); with this setting each session opens its own. These options come before claudette's and ssh keeps the first value it sees, so `-o BatchMode=no` here overrides claudette's; a `BatchMode` line in `~/.ssh/config` does not. |
| `detach_timeout` | how long the remote machine keeps a session waiting for the local machine to reconnect before it stops the remote claude: seconds, or `"90s"`, `"30m"`, `"12h"` (default `"12h"`) |
| `remote_claude` | claude command on the remote machine (default `claude`; `~/.local/bin` is on its PATH) |
| `forward_claude_env` | whether Claude Code's own variables set on the local machine reach the remote claude (default `true`). These are the `ANTHROPIC_*`, `CLAUDE_*`, `DISABLE_*`, `ENABLE_*`, `MCP_*` and `VERTEX_REGION_*` variables, Claude Code's others such as `MAX_THINKING_TOKENS`, `API_TIMEOUT_MS` and `DO_NOT_TRACK`, and the credentials it reads: `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN` (with its refresh token and scopes), the Foundry, AWS and Bedrock keys and `MCP_CLIENT_SECRET`. Provider and endpoint settings (`ANTHROPIC_BASE_URL`, `CLAUDE_CODE_USE_*`, Bedrock, Vertex and Foundry settings) pass unchanged, so the remote claude uses the provider, endpoint and credential you set on the local machine, as a local claude would; the endpoint has to be reachable from the remote machine. claudette holds back the variables that name a file or folder on the local machine (`CLAUDE_CONFIG_DIR`, `CLAUDE_CODE_TMPDIR`, the mTLS key and certificate, …), what a claude on the local machine sets for its own children (`CLAUDE_CODE_SESSION_ID`, its messaging token, …), and other keys and tokens in those families, such as an `MCP_*_TOKEN` for a server. The `env` of your settings files passes the same way, except its credentials, which stay on the local machine with the rest of its login (`apiKeyHelper` and the like). |
| `forward_env` | more variables to pass to the remote claude, whatever they are and whether or not `forward_claude_env` is on: `["AWS_REGION", "AWS_PROFILE"]` for Bedrock, or `["GITHUB_TOKEN"]`, for example. Forwarded values never appear on the remote command line, where other users of the remote machine could read them (see [design](design.md#the-helper)). |
| `log` | file that claudette appends to: every message between claudette and claude, every file the remote claude asks for, and what MCP servers on the local machine write to stderr. It contains prompts, file contents and the forwarded variables' values. |
| `prefix` | what marks claudette's own commands (default `+`, as in `claudette +doctor`). Any first argument that starts with it goes to claudette, so pick something no prompt starts with. A prefix starting with `-` is refused. |

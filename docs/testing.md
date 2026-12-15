# Testing

English · [简体中文](zh-CN/testing.md)

```sh
scripts/test.sh
```

Everything runs in containers (`tests/docker/compose.yaml`) on an internal network without internet
access. The end-to-end suites are their own Bun package in `tests/`, which the local machine image
installs at `/app`:

- `remote` runs sshd, sshfs, bubblewrap and the real Claude Code CLI, which talks to `mockapi`.
- `mockapi` is a scripted Anthropic Messages API (`tests/mock-api/server.ts`). Tests register a
  conversation, made of tool calls and then text that can quote the last tool result, and check every
  request claude made, including its tool list and system prompt.
- `local` holds claudette, built from this crate, plus Bun, the Agent SDK, ssh and git for the
  tests. The image leaves out the Agent SDK's bundled `claude` and fails to build if any `claude`
  binary is present, so every tool call has to run here. There is no ripgrep either: Grep is built in.
- `t3` and `paseo` are the local machine with the real T3 Code server (0.1.7) or Paseo daemon (0.15.3),
  driven through their command-line clients.

| Suite | Covers |
|---|---|
| `cargo test` | argument rewriting and the caller's tool restrictions; ssh command quoting and cleanup, run through a real `sh`; the environment allowlist; permission rules; the relay's rewriting; the socket servers; each local tool; the SFTP servers' containment and write rules, the user's links followed to Markdown files only and never back into a folder already passed through, and the sessions folder's path rewriting; a mount's warm start as its server answers it; user content revalidated together at expiry, matching file bodies reused only for the same path, hidden plugin files kept out, invalid digest lists rejected and unsupported refreshes falling back to ordinary reads; the near end in front of a real sessions server: lookups answered from what it knows until a change drops them, transcripts written behind ending up on the local machine exactly as the local machine writes them, new or resumed, a transcript larger than one read fetched whole though it grew, one read from its start fetched through the handle claude opened once its first part has been read, a few reads at a time, up to the copy limit and not past it, holding only its own reader and keeping requests in order, what it fetched answering later opens for 10 seconds, dropped by a request that may have changed the transcript, and becoming the copy only of that transcript and only while the local machine's file has the same content, a change elsewhere, a second reader, an open that fetches and the end of the mount during a fetch, a file that grew, was replaced, renamed over or removed under its reader, one past the fetch limit appended to behind with only its end kept, written before that end and cut as the local machine does it, one whose open or write the local machine refuses not kept, and a write still waiting when the session ends reported; the settings view and its round trip, exec-form hooks run without a shell, CwdChanged and FileChanged fired here and `CLAUDE_ENV_FILE` reaching the local Bash; plugins: which installation, their MCP servers named with their options filled in, the options' sources, their manifest's view, the plugin store's path translation; MCP configuration and approval; folder names and path mapping; sessions finding each other without a registry, addressing by name and id, idle notices, removing a dead run's folder; release versions compared as numbers, `SHA256SUMS` entries found per file, a session's build still giving the bytes it was hashed from after `+update` replaced it; a reconnect going through while the old connection takes no frames, each unacknowledged frame arriving once and in order on the new one; opening a named pipe through a mount failing at once, a project's settings file included; a mount whose sshfs or whose server dies unmounted and what is left of it stopped, and a plugin command no longer waiting on a store whose server died; which leftover processes and mounts a sweep takes (claudette's orphans once old enough, an ended session's group and the servers it started) and which it leaves (live sessions, an sshfs started by hand, another user's), a dead run's macFUSE mounts taken while the user's own macFUSE mount elsewhere and another user's stay, nothing swept when the process listing fails or isn't one it can read, a planned unmount left once a live server holds the folder again, and a real sweep stopping an ended session's sshfs and the server that left its group |
| `tests/e2e/session` | Agent SDK `query()` with T3-style options, through claudette and ssh to the real claude: tool routing, the built-in allowlist, permission modes and prefix rules, denials, plan mode, http, stdio and in-process MCP servers, a local server's elicitation reaching the host's `onElicitation` and the answer reaching the server, its roots answered with the local folder, a remote MCP server across `setMcpServers`, transcripts written to the local machine through the sessions folder, resume, a fork that stays on the local machine, interrupt, `--add-dir`, a project skill, a saved "always allow", project hooks run on the local machine with a readable `transcript_path`, the user's skills, agents, settings and hooks delivered while their login and credentials stay behind, a skill and a folder of commands linked from elsewhere on the local machine, an installed local plugin on by default with its skill (its options filled in), hook and MCP server run on the local machine, a user-level "always allow" saved on the local machine, `Read(…)`/`Edit(…)` deny and ask rules against bare allows, settings `env` in local machine commands, `additionalDirectories`, the remote user's configuration kept out, passthrough, doctor reporting links left to the remote machine until a browser is chosen, and `+setup --unanswered` without a terminal asking nothing and naming the unanswered settings |
| `tests/e2e/direct` | `claudette -p`: tools on the local machine, acceptEdits through the hook, no edits without approval, T3 Code's repository-reading text generation, `--tools ""`, `--mcp-config` servers and their prompts as slash commands, a local stdio server's stderr kept out of the terminal and written to the log, a local server's roots and its elicitation (cancelled with nobody to ask), `.mcp.json` approval, a remote server with its secret kept off the command line, the remote machine's own servers kept out, `claude mcp add/list/get/remove` writing `~/.claude.json` and `.mcp.json` (an unparsable `~/.claude.json` left alone) and reporting each server's health, a remote server's checked on the remote machine, a stdio one and an http one, a `headersHelper` token reaching a local http server and staying off the command line, an OAuth server signed in with `claude mcp login` through a local callback, its tool calls carrying the token, and `logout`, `claude plugin marketplace add` and `install` writing the local machine's plugin store and settings with local paths, the next session loading the plugin, `$BROWSER` and `xdg-open` left alone until `browser` is set, then a link a remote server opens with `$BROWSER` handed over through the remote machine's `127.0.0.1` and loaded on the local machine through the proxy from the remote machine's `localhost`, in a stand-in for claudette's managed browser with its own profile, the proxy, remote DNS and WebRTC settings in its `user.js`, the remote machine's time zone, and a made-up identity that claims the local machine's Linux, and a plain `http:` link to another host refused, `+browser` opening a page from the remote machine's `localhost` in that browser without any session and ending when the window goes away, or asking for a browser when none is chosen, a managed browser that connects around the proxy getting no link, a missing one opening nothing, with `browser = "installed"` the link opened in a profile of its own in a stand-in for the local machine's default Chromium, found through `xdg-settings` and its desktop entry, reaching the remote machine's `localhost` through the proxy, the proxy stopped when the session ends, the proxy kept while another session still runs after the one that started it ended, and stopped with the last, a session and a passed-through command run without ssh's variables, `pbcopy` and `pbpaste` on the remote machine reaching the local clipboard, the sandbox, resuming a session an SDK host started, `--continue`, the remote machine's earlier sessions moved to the local machine, cleanup |
| `tests/e2e/agents` | ListAgents and SendMessage between this local machine's sessions: the local versions replace Claude Code's, the listing shows projects and status, a message starts a turn in an idle host session marked as from another session, `notify_when_idle`, a session in another runtime folder and one run on the remote machine itself are not listed; background-session commands and `--bg` refused, agent teams and the remote machine's own agent view forced off |
| `tests/e2e/interactive` | Claude Code's interactive interface in a pseudo-terminal: the trust prompt, an edit and a command on the local machine, exit, cleanup, and Claude Code's own `/resume` list showing that session beside one a local claude wrote before the switch; `/theme` and a permission rule saved to user settings during a terminal session landing in the local machine's `~/.claude/settings.json` under the built-in name, beside the local machine's own keys, with the remote machine's own settings untouched; `←` and `/bg` starting no background service on the remote machine; a terminal session asking where links open when nobody has chosen, saving the answer and then starting |
| `tests/e2e/helper` | the helper copied to the remote machine once and reused, nothing of a run left behind; a first run that copies the helper while carrying a 3 MB resumed transcript; a host session whose connection is cut mid-tool-call finishing the call and the reply; a `-p` run stopped (SIGSTOP) with its link cut, resumed; a session whose local machine never comes back ending on the remote machine after the detach timeout and cleaning up; a message reaching a session that skips permission prompts; another version's upload pruning an unused old build but keeping the one a running session holds, which goes once the session has ended; a session whose build is removed anyway having its next tool call refused; a session whose shell on the remote machine is killed leaving no sshfs, mount or run file there; a mount whose sshfs dies mid-session gone within seconds, with the notice; a new session stopping what earlier claudette sessions left running there and nothing else |
| `tests/e2e/fixes` | the Cron tools offered; a host's session-scoped "always allow" covering a tool's other paths while an ask rule still holds |
| `tests/t3` | T3 Code runs a thread whose Bash, Write and Read run on the local machine, and resumes it after a server restart |
| `tests/paseo` | Paseo runs an agent whose commands and file reads run on the local machine, and resumes it after a daemon restart |

Not covered yet:

- A macOS remote in a whole session. Its `sandbox-exec` profile has been checked on its own (the
  Keychain login, Claude Code's files, the closed home folder), but sshfs on macOS (macFUSE or FUSE-T)
  hasn't been run.
- `CLAUDE_SECURESTORAGE_CONFIG_DIR`, which Claude Code doesn't document, is what keeps the login
  shared with the run's own Claude Code folder. It is checked on Linux with 2.1.319; on macOS its
  effect is read from Claude Code's code, not tested.

## Playground

`scripts/playground.sh` gives you a remote machine to try claudette against by hand: the test image's
`remote` container on `127.0.0.1:2222`, with internet access. `up` builds claudette for this machine
and the container, starts it and sets up ssh with a config of its own in `target/playground`, so
`~/.ssh` is neither read nor changed. Building the Linux binary needs zig and cargo-zigbuild (see
`scripts/build.sh`).

```sh
scripts/playground.sh up
eval "$(scripts/playground.sh env)"            # point claudette at it, in this shell
eval "$(scripts/playground.sh env mock)"       # or: the same against the mock API, no login needed
cd ~/some/project && claudette -p "hi"
```

`env` prints `CLAUDETTE_HOST`, `CLAUDETTE_SSH` and an alias for the `claudette` it built; `env mock`
adds the variables that send Claude Code to the mock API. With the mock, `scenario <id> '<steps>'`
scripts its replies for prompts that contain `[[scenario:<id>]]`: each step is a tool call
(`{"tool": "Bash", "input": {…}}`) or a text, which may quote `{{last_tool_result}}`. `ssh` opens a
shell in the container, and `down` stops it (`down -v` also deletes the login and the ssh key).

`scripts/bench-sessions.py [counts…]` runs that many `-p` sessions at once against the playground's
mock API (1, 2, 4 and 8 by default), each on its own project with a Read and a Bash call that lasts
3 seconds. It prints each session's time and the peak memory on both machines, counting Claude
Code's own processes apart from claudette's.

## Development

Building needs Rust 1.88 or later through rustup, and [zig](https://ziglang.org) with
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild), which link the static Linux builds:

```sh
brew install zig && cargo install --locked cargo-zigbuild
scripts/build.sh     # dist/claudette-{darwin,linux}-{arm64,x64}; the macOS builds need a Mac
cargo test           # unit tests
scripts/test.sh      # end-to-end tests, in containers (needs Docker)
```

CI runs the unit tests on Linux and macOS, builds the four platforms, tests the installer and runs
the end-to-end tests. Pushing a tag that matches `Cargo.toml`'s version, such as `v0.1.0`, publishes
a release with the builds and their `SHA256SUMS`, which the install script downloads.

A pull request must pass `cargo test` and `scripts/test.sh`. A change in behavior comes with a test
that would catch it breaking: unit tests sit beside the code, and end-to-end tests in `tests/e2e`
drive the real Claude Code in containers. Update the docs the change makes stale, including the
coverage table above, and their Chinese versions in `docs/zh-CN` (`README_zh-CN.md` for the README).
Follow the style of the file you change.

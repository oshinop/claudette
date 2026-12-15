# Design

English · [简体中文](zh-CN/design.md)

claudette looks at its arguments and takes one of four paths:

| Arguments | Path | How tools reach this machine |
|---|---|---|
| `--input-format stream-json --output-format stream-json`, which the Agent SDK passes | SDK relay | the SDK's control channel, on the same ssh connection |
| Claude Code's own commands: `auth`, `doctor`, `--version`, `--help` and the rest (`mcp` is claudette's own, and `plugin` works on this machine's plugin store: see [MCP servers](#tools-settings-and-mcp-servers) and [Plugins](#plugins)) | passthrough, run remotely as is under the helper | not needed; links and the clipboard reach this machine ([Links and the clipboard](#links-and-the-clipboard)) |
| `+…`: claudette's own commands (`claudette +help`); the prefix is the `prefix` setting | here | not needed |
| Anything else: interactive, a prompt, `-p` | direct | the helper on the remote machine as claude's stdio MCP server and hooks, connected to Unix sockets the holder serves there and carries back here |

Both tool paths mount the workspace, serve the same local tools and make the same permission
decisions. They also apply the caller's tool restrictions to the local tools: `--tools`, and bare
tool names in `--allowedTools` and `--disallowedTools`.

## The workspace

Each run serves the project over SFTP through a Unix socket the helper listens on at the remote
machine, and `sshfs -o passive` mounts it there. claude runs in the mounted project:

- The remote folder is `~/.claudette/ws/<machine>/<name>-<hash>`. `<machine>` is a hash of this
  machine's OS identity (the hardware UUID on macOS, `machine-id` on Linux), which stays the same
  when the machine is renamed; `<hash>` is of the project's real path. Each project, and so each
  worktree, has its own folder.
- The mount is read-only, except for Claude Code's own files: `.claude/`, `.mcp.json` and
  `CLAUDE*.md`. It leaves out `.git`, `node_modules` and what git ignores (`.gitignore` files,
  `.git/info/exclude`, the global excludes file), so the remote Claude Code's file index sees what a
  local claude's `@` file picker would and never walks build output over the network. Claude Code's
  own files show even when ignored, and `"respectGitignore": false` in its settings serves ignored
  files too. Nothing outside the project is reachable, through `..` or a symlink.
- On Linux, bubblewrap gives each session a private mount at the stable folder, so sessions in one
  project never share a mount. Without bubblewrap (macOS), the mount is the folder itself, or a
  sibling of it while another session holds it.
- The remote claude always runs confined: it sees nothing of the remote home folder but the
  workspace, Claude Code's own state (`~/.claude`, `~/.claude.json`) and its installation. It cannot
  read other projects or write outside them. bubblewrap enforces this on Linux, `sandbox-exec` on
  macOS; a remote machine with neither refuses the session. On macOS the profile leaves the login
  Keychain reachable, where Claude Code keeps its login.
- The mount and the run's sockets go away when claude exits, however it exits. If the mount ends
  early (sshfs crashed), claudette says so on stderr.
- A mount whose server dies never leaves claude waiting on it. FUSE-T serves each mount on macOS as
  a hard NFS mount through its own `go-nfsv4`, with no mount option for a timeout, so a read waits
  for as long as that server is gone. Every 2 seconds the run checks each mount's sshfs and, on
  macOS, the `go-nfsv4` it started; when either has died, it stops the other and force-unmounts
  the mount, so claude's reads there fail instead of waiting. The plugin store that
  `claudette plugin` mounts is watched the same way.
- When the run's shell on the remote machine ends, the holder stops whatever it left: the processes
  of its group, the `go-nfsv4` servers they started, which run in sessions of their own, and their
  mounts, then removes the run's files. This covers a shell killed with SIGKILL, whose own cleanup
  never ran. A graceful unmount gets 3 seconds before the mount is forced.
- Each holder, as it starts, stops what earlier runs of this remote user left behind with nobody to
  stop it: an sshfs in passive mode (`-o passive`, which sshfs 2 shows as `slave`) or a `go-nfsv4`
  whose mount point is a workspace folder or a run's `/tmp/claudette-<run>.*`, whose parent is gone
  (PPID 1), and that has run for at least a minute; and it force-unmounts those folders when
  nothing serves them. An sshfs started by hand, or mounting anywhere else, is left alone.
- A sweep removes nothing it can't account for. It lists the mounts before the processes, so a
  mount that appears in between is listed with its server, and it skips everything when `ps` or
  `mount` is missing, fails or lists nothing it can read. Just before forcing each folder it lists
  them again and leaves the folder if it is no longer mounted or a server it isn't stopping now
  serves it, such as a session that started meanwhile in the same workspace folder.

Through the mount the remote claude loads the project's settings, skills, commands, agents and
output styles itself, and `@` mentions and autocomplete show your files. Its own file and shell work
still goes through the local tools.

### The near end of a mount

Every mount of this machine (the project, the sessions folder, your user content, the plugins) goes
through the helper on the remote machine (`__helper sftp`), which sshfs talks to. On a slow link
claude waits on each request it makes through a mount, one after another, so the near end answers
what it already knows:

- **A warm start.** Before the run starts, claudette asks each mount's own server here for what
  claude reads first: the server's greeting, the project root's listing, `.claude/` and
  `.mcp.json`, your skills, agents, commands and output styles, the plugins' views, the sessions
  folder's listing and its auto memory. Markdown and JSON files up to 64 KB come with their
  contents, up to 256 KB a mount, and so does every skill's `SKILL.md` and every agent, command and
  output style file, up to 8 MB. The warm start travels with the run's first frames. Since the
  answers come from the same server, hidden names stay hidden and settings files arrive as their
  views. The mounts come up, and claude starts, without waiting for this machine.
- **A short cache.** Attributes and complete listings, warm or fetched, answer for 10 s; a complete
  listing also answers that a name is not there. sshfs's own cache is off under the near end. A
  change made through the mount drops what it touches. A change made on this machine shows within
  those 10 s.
- **Revalidation of read-only mounts.** After 10 s, the next lookup, directory open or file open
  on the user content or plugin mount requests a new bounded snapshot for that mount. The remote
  machine sends up to 4,096 SHA-256 digests covering each path and its cached bytes. The local
  machine sends fresh listings and attributes and omits matching file bodies. The remote machine
  checks each reference before replacing the cache. Unsupported requests, invalid references or
  responses over 3 MiB fall back to ordinary SFTP reads. Project and session mounts do not use this
  extension.
- **Write-behind** for transcripts (see [Sessions](#sessions)).

Anything else goes to this machine.

Each connection to a mount's server here is served on a thread of its own, so a file whose read
blocks (a network disk that stopped answering) holds only that mount, never the session's link or
its other mounts. Opening a named pipe, a socket or a device through a mount fails at once rather
than waiting for a writer, including the project's settings files, which claudette reads to show
claude its view of them.

The environment prompt includes the working directory's and its ancestors' memory files. When a
local Read, Edit, Write or NotebookEdit first touches a file below a working directory, the tool
result also includes each not-yet-loaded `CLAUDE.md`, `.claude/CLAUDE.md` and `CLAUDE.local.md` in
that path, from the nearest directory last. A `Read` deny rule skips a memory file. This matches
Claude Code's lazy loading of subdirectory memory without repeating the files already in the prompt.

## The helper

Sessions run under the helper: claudette's own binary, run on the remote machine. claudette puts it
there itself: on a session's first connection it checks for the build for the remote machine's
platform in `~/.claudette/bin/<sha256 prefix>/claudette` and copies it there if it is missing (a
temporary name, checked against its checksum, then renamed). A release carries builds for macOS
and Linux on arm64 and x86-64 next to the executable, so a local Linux machine can drive a Mac and
the other way round. `claudette +doctor` makes the same check and reports the helper's version.

A session holds its builds open from its start. `claudette +update` renames new builds over them,
so a session that started before reconnects to the helper it started with, and copies that build
again if the remote machine removed it. The next session runs the new build on both machines.

Local machines on different versions share the remote machine's `~/.claudette/bin`, each running
its own build. Each holder keeps a shared lock on its build's folder (`.lock`) while it lives. After
an upload, the new build prunes the folder: it keeps the two most recently copied builds and any
build a holder has locked, and removes the rest. If a build is gone all the same (removed by hand,
or in the moment before a new holder takes its lock), claudette's PreToolUse hook in a terminal or
`-p` session refuses every call, since it can no longer check your permission rules.

For each run the helper starts a holder, detached from ssh, with its state in
`/tmp/claudette-<run>.*` (mode 0600, removed at the end). The holder runs claude (on a terminal
it owns for the interactive interface, on pipes otherwise) and serves the run's Unix sockets: the
local tools, the permission hook, the mounts, the settings callbacks. ssh's own stdio carries
everything, as numbered frames each side acknowledges, so a run that crashes leaves nothing on the
shared ssh connection.

Nothing private goes on the remote command line, which any user of the remote machine can read
(`ps`). claude's environment arrives in the run's first frame, and the holder sets it. The
session's settings, the appended system prompt (your `CLAUDE.md` files, git status), the MCP
configuration and the mounts' warm starts arrive as frames ahead of it; the holder writes them to
files only the remote user can read and removes them at the end. The first connection sends them
right behind its greeting, without waiting for the helper's. A command passed through as is
(`claude auth`, `--version`) runs under a holder the same way, with only its environment and the
socket for links and the clipboard.

When the connection drops (this machine sleeps, the network changes, ssh dies), the session waits:

- claude keeps running on the remote machine. Its reads through the mounts, its tool calls and the
  messages sent to it wait, and none of them fails.
- claudette reconnects on a new ssh connection after one second, then backs off to every 15
  seconds, and says so on stderr. Each side resends the frames the other had not acknowledged, so
  nothing is lost or repeated.
- The holder keeps a session whose claudette never comes back for `detach_timeout` (12 hours
  by default), then stops claude and cleans up. A new claudette cannot take over a waiting session:
  if this machine's process is gone, the session is too.
- While the connection is down, pressing Ctrl-C twice in a terminal session, or sending claudette
  SIGINT, SIGTERM or SIGHUP, ends claudette on this machine at once. The holder then keeps the
  session as above. A Ctrl-C pressed during the outage is not passed on after a reconnect; other
  keys are.

The helper runs outside the sandbox; claude and everything it starts stay inside it.

## Sessions

A project's sessions live on this machine, in `~/.claude/projects/<project>` (or under
`CLAUDE_CONFIG_DIR`), where a local claude keeps them. Each run serves that folder over SFTP too. The
remote machine mounts it, and the run's own Claude Code folder shows it as claude's sessions folder
for the workspace, `projects/<workspace>` (see
[Tools, settings and MCP servers](#tools-settings-and-mcp-servers)). It is a mount beside that
folder, since neither macFUSE nor fusermount allows a mount on a FUSE volume. So, with no copying:

- `--continue`, `--resume <id>` and the `/resume` list see every session of the project: the ones a
  local claude wrote before you switched, and the ones started through claudette, from a terminal
  or from a host.
- Hosts find their transcripts where they look (T3 Code before it resumes a thread, the SDK's
  `forkSession`), and a fork made here resumes on the remote machine.
- The remote machine keeps no session history on its disk. Sessions it kept for the project before
  move into the folder on the first run (a move that fails is tried again on the next).
- claudette turns the remote folder's paths in what claude writes into this machine's, one complete
  line at a time, so the transcripts read as a local claude's. Nothing outside the folder is
  reachable, through `..` or a symlink.

Only the claude whose session it is writes a transcript, so the near end of the sessions mount
writes it behind. It keeps a copy of each transcript claude creates or appends to, as this machine
has it (the same code turns the remote paths into this machine's), and answers claude's opens,
writes, lookups and reads of it at once. Each write still leaves for this machine as it is made, in
order, on a handle the near end chose. So once the near end has a transcript's copy, claude never
waits on this machine to open it, and a hook here that reads the transcript finds what claude wrote
before running it.

This machine's answers are only checked. A write, or an open to write, that it refuses fails
claude's next write or close of that file and drops the copy, so this machine serves that
transcript again. An open to read that it refuses fails the reads on that handle; the copy goes then
if no other handle is on it, and otherwise once those are closed. The notice goes to stderr at once
or, on a terminal, at the end of the session, since claude's interface owns the terminal until then.
While this machine is away, the near end keeps answering writes until 16 MB are waiting to leave;
then claude's next requests wait too. At the end the session waits until this machine has confirmed
the last write. A transcript being resumed (`--resume <id>`, or the latest with `--continue`) comes
whole with the warm start, up to 8 MB.

Any other transcript claude reads from its start is fetched whole, up to 64 MB, once claude has read
its first 512 KB. The near end reads it through the handle claude opened, 256 KB at a time with four
reads on the way, and answers that handle from what it fetched until claude closes it. Other
requests go on meanwhile. One transcript is fetched at a time; claude closing the handle, or an open
that needs a fetch of its own, ends the fetch, and the reads it held go to this machine. For 10
seconds the fetched bytes also answer new opens to read that transcript, unless a request changed it
since claude opened it or claude's reading of another transcript started a fetch in between.

When claude opens a transcript to write and the near end has no copy of it, the open waits while the
near end asks this machine for the file's size and, when it fetched the transcript in the last 10
seconds, for a SHA-256 of its content. If the fetched bytes have that hash, they become the copy, up
to the 64 MB they can be. Otherwise a transcript of up to 8 MB is fetched then. Of a larger one
opened to append, only the last megabyte is kept: appends and reads of the end are answered on the
remote machine, reads of what comes before go to this machine, and every write is still sent
behind. A larger one opened to write without appending is written through, a round trip per write.
A copy stays in the near end's memory until the session ends.

A host with its own session store (`--session-mirror`) still gets claude's mirror frames, with the
paths its store expects.

The project's two settings files reach claude through a view:

- A command hook (shell form, or exec form with `args`), the status lines (`statusLine`,
  `subagentStatusLine`) and `fileSuggestion` become a call back to this machine, where the command
  runs in the project with the hook's input made local (paths, and `Write` rather than
  `mcp__cc__Write`). A formatter hook rewrites your file, here. A hook that exits with 2 blocks as it
  would locally.
- The other hook types stay on the remote machine, where Claude Code runs them: an `http` hook's
  request leaves from there, a `prompt` hook is one model call, an `agent` hook's subagent gets the
  session's tools (the local ones included), and an `mcp_tool` hook calls the server wherever it runs.
- CwdChanged and FileChanged fire here and never on the remote machine, whose claude has no shell of
  its own and doesn't see your files change: CwdChanged when the local Bash tool's `cd` changes
  folder, FileChanged when a file its matchers name in the shell's folder (or a hook's `watchPaths`)
  is created, modified or deleted, checked once a second. What SessionStart, Setup, CwdChanged and
  FileChanged hooks write to `CLAUDE_ENV_FILE` reaches the local Bash tool's later commands; what
  CwdChanged and FileChanged wrote is dropped at the next folder change.
- Rules and matchers that name a replaced tool (`Write`, `Edit|Write`) cover the local tool too, and
  `Bash(…)` rules hold for the local Bash.
- What claude writes back, like an "always allow" saved for the project, is turned back first, so
  `.claude/settings.local.json` on this machine reads `"allow": ["Write"]`, as a local claude would
  have written it.

## Tools, settings and MCP servers

The remote claude gets an explicit list of built-in tools (`--tools`): the ones that stay within its
session or reach the web, such as Task, Skill, WebFetch and WebSearch, narrowed further by the
caller's own `--tools`. Local tools replace the file and shell tools, and ListAgents and
SendMessage too (see [Sessions reaching each other](#sessions-reaching-each-other)). LSP, Monitor
and the worktree tools are off, and so is any built-in a newer Claude Code adds until claudette
lists it.

It loads the settings sources the caller asks for (all of them by default) and only the MCP servers
claudette passes (`--strict-mcp-config`).

Its Claude Code folder (`CLAUDE_CONFIG_DIR`) is the run's own, mounted with sshfs at
`/tmp/claudette-<run>.config` and served by the helper on the remote machine. It shows each file from
where it belongs:

- **From this machine:** `~/.claude/settings.json` and `keybindings.json`, and `skills`, `agents`,
  `commands` and `output-styles`. Those four come from a read-only mount of yours that follows links
  wherever they lead but serves only folders and Markdown files, so nothing else of your `~/.claude`
  (credentials, sessions, history, caches) is reachable through it. A link back into a folder it
  has already passed through is left out. Claude reads the other files of a skill, and runs its
  scripts, through the local tools. Plugins come from mounts of their own (see [Plugins](#plugins)).
- **From the remote user, shared** with every local machine and with claude run on the remote
  machine itself: `~/.claude.json` (onboarding, folder trust, the account) and the rest of
  `~/.claude` (history, plugins, caches).
- **The login** isn't in the folder at all. `CLAUDE_SECURESTORAGE_CONFIG_DIR` keeps it where Claude
  Code always keeps it, in the Keychain on macOS and in `~/.claude/.credentials.json` on Linux.

So each local machine's sessions use its own configuration, and the remote machine's own
`~/.claude/settings.json` plays no part.

Your settings reach the remote claude through the same view as the project's: hooks and the status
line call back here, and rules that name a replaced tool cover the local tool too. What belongs to
this machine stays out: its login (`apiKeyHelper`, the cloud credential helpers, and the credentials
in `env`), the `env` variables that name its paths or its sessions (see
[configuration](configuration.md#configure)), its plugins and marketplaces, and
`permissions.additionalDirectories` (applied here instead; see below).

What the session saves to either file comes back to your `~/.claude`: an "always allow" saved to user
settings, by a host or in the terminal, the theme, a `/config` choice. claude saves by writing a
temporary file beside the original and renaming it over. The helper keeps such a save on the side
the file belongs to and sends it here as soon as it lands; claudette waits for those to arrive
before it ends. A save is applied as a change: the rules and keys the session changed, relative to
what it was given, go into your file as it is now. So this machine's own keys stay, and so does an
edit you made here meanwhile, unless the session changed the same key. The view is undone first,
so the file reads `"allow": ["Write"]`, as a local claude would have written it.

Two sessions lock and rewrite `.claude.json` through mounts of their own, so the folder's mount
caches nothing (sshfs's directory cache and the kernel's name, attribute and, on macOS, data caches
are off). A cached entry would show one session a lock the other has released or, on macOS, let it
write over the other's change.

Your `~/.claude/CLAUDE.md` goes in the environment prompt, with the project's. claudette expands
imports in those files locally with Claude Code's rules: relative paths resolve from the importing
file, `~/` from home, and imports are depth-first, so imported instructions precede the file that
names them. It includes cycles and duplicate paths once, skips missing imports, and stops after
four hops.

Some settings apply only to tools, and claude can't apply them to the local tools because it sees
those as MCP tools. claudette applies them itself, from every settings file claude loads (user,
project, local, the caller's `--settings`) and from `--allowedTools` and `--disallowedTools`:

- `Bash(…)` rules.
- `Read(…)` and `Edit(…)` path rules, with Claude Code's semantics: gitignore patterns anchored by
  `//`, `~/`, `/` (the settings file's own root) or the working directory; deny beats ask beats
  allow; `Read` covers Read, Glob and Grep, `Edit` covers Edit, Write and NotebookEdit, and a `Read`
  deny also blocks Edit and Write. A deny is checked again when the tool runs, so no approval (a
  pre-approval, a mode, a host's answer) can lift it, and searches leave denied files out. For an ask
  rule, the remote claude gets an ask rule for the covered `mcp__cc__*` tools, so a call reaches the
  permission check even when a bare allow (`Write`) covers the tool; claudette then approves the
  calls the ask rule does not cover, as that allow would have.
- `env`, for the Bash tool's commands, hooks and MCP servers started here (not provider variables).
- `permissions.additionalDirectories` (`~/` and relative paths expand as in Claude Code): working
  directories for the local tools, as `--add-dir` makes them.

Every MCP server is defined on this machine, and each says where it runs:

| Defined in | Runs on |
|---|---|
| `~/.config/claudette/mcp.json`: user scope, or local scope for this project | the remote machine, for servers added with `--remote` (others here) |
| The project's `.mcp.json`, once approved | this machine |
| This machine's `~/.claude.json`: user scope, and local scope for this project | this machine |
| The host's `--mcp-config` or `setMcpServers`, and its in-process servers | this machine (in-process ones stay in the host) |

Manage them with `claude mcp`, which works as Claude Code's on this machine's files (user and local
scope in `~/.claude.json`, project scope in `.mcp.json`), plus `--remote`, which keeps the server in
claudette's own file:

```sh
claude mcp add --scope user fs -- npx @modelcontextprotocol/server-filesystem .
claude mcp add --remote --transport http docs https://example.com/mcp -H 'Authorization: Bearer …'
claude mcp add --scope project lint -- node tools/lint-mcp.js    # writes .mcp.json
claude mcp list
claude mcp remove docs
```

claudette leaves a `~/.claude.json` that does not parse untouched. Adding a server whose
name its scope already has fails, as in Claude Code, in either file. `list` and `get` print Claude
Code's statuses after connecting to each server: here for local servers, and for remote ones through
the helper's `probe` command on the remote machine, one ssh call for all of them.
`add-from-claude-desktop` reads Claude Desktop's configuration on this machine (macOS, or WSL's
Windows user folder) and offers its stdio servers in Claude Code's picker. `claude mcp serve` is not
available.

On a name clash the host's servers win, then claudette's own (local scope over user scope), then
`~/.claude.json`'s local scope, the project's `.mcp.json`, and `~/.claude.json`'s user scope.
`${VAR}` and `${VAR:-default}` expand from this machine's environment, for remote servers too.

- Servers that run here reach claude through the relay or a socket the helper serves, so a server
  on this machine's `localhost` (T3 Code runs one) works, and tokens in headers stay on this
  machine. The bridge forwards MCP tools, resources, prompts, completions and server notifications
  unchanged. For Streamable HTTP it also keeps the optional GET event stream open and resumes it
  after a disconnect, and falls back to SSE at the same URL when the server refuses the first POST.
  WebSocket servers (`"type": "ws"`) connect from here too.
- The bridge declares Claude Code's client capabilities (roots, form and URL elicitation). It answers
  `roots/list` itself with the session's local folders. An elicitation goes to claude over the socket
  in a terminal or `-p` session; in an SDK session the relay sends it to the host as Claude Code's
  `elicitation` control request and returns the host's answer to the server, `cancel` when the host
  answers with an error.
- A `headersHelper` runs here, as Claude Code runs it: in a shell, from the project folder (local
  scope, `.mcp.json`), `~/.claude` (user scope) or the plugin's root, for at most ten seconds, without
  credential-like variables when a repository or plugin supplied it, and again after a tool call
  answered 401 or 403.
- OAuth runs here too, through `rmcp`'s authorization support: discovery from the server's 401
  challenge, dynamic client registration unless `oauth.clientId` names a client, PKCE, the server's
  URL as the `resource`, and a loopback callback on a random port or `oauth.callbackPort`. A
  server's tokens, registration and client secret live in
  `~/.config/claudette/mcp-oauth/<sha256>.json` (`0600`), keyed by scope, project, name, URL and
  client id, so a server added again at another URL starts over. The bridge sends the token only
  when the server's `headers` and `headersHelper` give no `Authorization`, refreshes it when it
  expires or a call gets 401, and retries that call once.
- The remote claude starts remote servers inside its sandbox, with their working directory in the
  mounted project. Their definitions reach the remote machine as a file only the remote user can
  read, sent with the run's first frames and removed at the end, never on a command line.
- A `.mcp.json` server runs once it is approved, as in Claude Code: by `enabledMcpjsonServers` (or
  `enableAllProjectMcpServers`) in `.claude/settings.local.json` or `.claude/settings.json`, or in
  this project's entry in `~/.claude.json`. claudette names the servers still waiting for approval.
  `claude mcp add --scope project` approves the server it adds.
- `claude plugin …` runs Claude Code's own plugin commands on this machine's plugin store (see
  [Plugins](#plugins)).

### Plugins

The plugins a session gets are the ones Claude Code would load on this machine: installed here
(`~/.claude/plugins/installed_plugins.json`, for the user or this project; this project's
installation wins) or named in `enabledPlugins`, and on: by `enabledPlugins` in the user, project
and local settings as `--setting-sources` loads them, the caller's `--settings`, then the managed
settings files, which win; or, when none names a plugin, by its manifest's `defaultEnabled` (on
unless it says `false`). claudette serves each one read-only over SFTP, mounts it at
`/tmp/claudette-<run>.plugins/<name>-<marketplace>` and loads it with `--plugin-dir`, so its skills,
agents, commands and output styles come from this machine. The view of the project's settings and
the caller's `--settings` leave out `enabledPlugins` and `extraKnownMarketplaces`, so the remote
claude installs and loads none of the remote machine's plugins; a save of the project's settings
keeps them as they are in the file here.

A plugin's hooks and MCP servers run here:

- Its hooks files (`hooks/hooks.json` and the ones its manifest names) and inline hooks go through
  the same view as the settings, so command hooks call back here, with `CLAUDE_PLUGIN_ROOT`,
  `CLAUDE_PLUGIN_DATA` (`~/.claude/plugins/data/<id>`) and `CLAUDE_PLUGIN_OPTION_<KEY>`.
- Its MCP servers (`.mcp.json`, then the JSON files and inline maps its manifest declares) join the
  servers that run here, named `plugin_<plugin>_<server>` so their tools keep Claude Code's names
  (`mcp__plugin_<plugin>_<server>__<tool>`). The mount hides `.mcp.json` and the manifest's
  declarations of them. A caller's server of the same name wins.

Its options (`userConfig`) are the values Claude Code saved here: `pluginConfigs` in the user
settings, the caller's `--settings` and managed settings, the sensitive ones from Claude Code's
credential store (`pluginSecrets` in the Keychain entry `Claude Code-credentials` on macOS, or
`~/.claude/.credentials.json`; read only for a plugin that has a sensitive option), then each
option's default. They fill `${user_config.KEY}` in its MCP servers and exec-form hook arguments
here. The remote claude gets the non-sensitive ones in `--settings`, under the id it gives a
`--plugin-dir` plugin (`<name>@inline`), and fills them into the plugin's skills and agents itself.

`claude plugin …` (install, enable, marketplaces, …) runs the remote machine's Claude Code on this
machine's store. Its Claude Code folder is a stage folder here, served over SFTP and mounted at
`/tmp/claudette-<run>.store`: `plugins` and `settings.json` there lead to `~/.claude`'s, and
anything else it writes is thrown away at the end. It runs in the stage's `project` folder, whose
`.claude/settings.json` and `settings.local.json` lead to this project's (for `--scope project` and
`local`). A local folder the command names (`marketplace add ./market`) and the local marketplaces
the store already records are mounted read-only beside them. The files that record paths
(`installed_plugins.json`, `known_marketplaces.json`, the settings files) show the mount's paths and
are written back with this machine's, so the store ends up as a local claude would have left it.
Nothing is installed on the remote machine.

## Links and the clipboard

The helper removes ssh's variables (`SSH_*`) from its environment as it starts, so the remote
claude, and everything the helper and claude start, sees no ssh session. Claude Code then acts as it
does in a desktop session: it opens links with `BROWSER` and, on macOS, copies with `pbcopy` instead
of OSC 52.

The run's setup writes scripts to `/tmp/claudette-<run>.bin`, which goes first on `PATH`: `pbcopy`
and `pbpaste` run `__helper copy <socket>` and `__helper paste <socket>`; when `browser` is `managed`
or `installed`, `claudette-browser`, exported as `BROWSER`, and `xdg-open` run
`__helper open <socket> <url>`. The socket is forwarded to this machine. A request is one line,
`open <port> <token> <time zone>`, `copy` (the copied text follows) or `paste`, and the answer is
`ok` (then the clipboard, for `paste`) or the error, which the helper prints before failing. The
clipboard here is `pbcopy` and `pbpaste` on macOS, and on Linux wl-clipboard in a Wayland session
or xclip or xsel in an X11 one.

[viahost](https://github.com/oshinop/viahost) opens the link; claudette uses it as a library. The
helper runs viahost's remote side on the forwarded socket, and claudette serves its local side,
with the profiles in `~/.config/claudette/browser`. The window goes online through `ssh -D` to the
remote machine, so sshd there has to allow TCP forwarding. With `managed` the window is viahost's
managed browser, Camoufox at the release viahost pins. `claudette +setup` has viahost download it,
fetching only the files this machine uses and checking them against the digest viahost carries. It
presents a made-up computer for each remote machine (viahost's design describes how it is drawn).
When claudette moves to a newer pin, `+setup --unanswered` downloads it, in a terminal. With
`installed` the window is the default browser in a profile of its own for each remote machine,
started with only its proxy and WebRTC settings.

`claudette +browser [url]` takes the same path with nobody on the remote machine asking. It runs
the remote machine's `xdg-open` under a holder with only the link scripts set up, so the window
proves it goes through the remote machine before it gets the page; with no URL, the remote side
answers with a start page naming the remote machine. `+browser` then waits until the window is
gone or it gets Ctrl-C, SIGTERM or SIGHUP. Each claudette process that opened a window records
itself in the profile, and the last one to end stops the proxy and quits the window, so a window
never outlives the sessions that use it.

`+setup` treats a key that is in neither `config.toml` nor a `CLAUDETTE_*` variable as unanswered;
every answer, `none` included, is written, so a question once answered is never asked again by
`--unanswered`. The install script, `+update` and every session started in a terminal run
`+setup --unanswered`, which asks only those in a terminal and otherwise prints which are
unanswered; a session goes on whatever the answer. `+setup` edits the file with `toml_edit`,
changing only the values whose answers changed and keeping their comments.

## SDK relay

The Agent SDK talks to `claude` over stdin and stdout using the stream-json control protocol.
claudette takes the place of that program. It starts the real `claude` on the remote machine with
`ssh -T` and rewrites the messages in both directions.

```mermaid
sequenceDiagram
  participant Host as Host + Agent SDK (this machine)
  participant Claudette as claudette (this machine)
  participant Claude as claude (remote, over ssh)
  Host->>Claudette: claude --input-format stream-json …
  Claudette->>Claude: same args − built-in Read/Write/Edit/Glob/Grep/Bash
  Host->>Claudette: initialize
  Claudette->>Claude: initialize + sdk server "cc" (with its handshake), toolAliases, local environment
  Claude->>Claudette: control_request mcp_message {server "cc", tools/call Edit}
  Note over Claudette: runs Edit on this machine, answers claude itself
  Claude->>Claudette: can_use_tool mcp__cc__Bash
  Claudette->>Host: can_use_tool Bash (built-in name, command-prefix suggestion)
  Claude->>Claudette: assistant / tool events
  Claudette->>Host: events with built-in tool names and local paths
```

The remote claude runs with its built-in file and shell tools turned off. claudette offers local
versions with the same names and inputs as an MCP server called `cc`, which it serves itself over the
control channel. The server's handshake goes out with `initialize`, so claude does not wait for it.
A host that sends no `initialize` before its first message gets claudette's own in its place.

The host never sees the `mcp__cc__` names or the remote folder. Tool calls show up as `Read`, `Edit`
and `Bash` with local paths, and permission requests reach the host under the same names. In
acceptEdits mode, edits inside the working directories are approved the way Claude Code approves its
own. An approved command prefix such as `npm test:*` covers later commands, never compound ones that
use `;`, `&&`, `|` or `$(…)`; saved to the project's settings, it holds in later sessions too.

Transcripts go through the mounted sessions folder (see [Sessions](#sessions)).

## Direct

Claude Code's interactive interface and `-p` have no host on a pipe to serve tools through. Instead,
they reach the local tools as ordinary stdio MCP servers:

```mermaid
flowchart LR
  subgraph local[This machine]
    T[your terminal] --- CT[claudette]
    CT --> S1[(socket: local tools)]
    CT --> S2[(socket: permission hook)]
    CT --> S3[(sockets: workspace, sessions, settings callbacks)]
    S1 --> FS[(project files, git, shell)]
    S3 --> FS
  end
  subgraph mini[Remote machine]
    H[helper: holder] -->|terminal or pipes| C[claude, interactive or -p]
    C -->|stdio MCP| N1[helper: mcp]
    C -->|hooks| N2[helper: hook, notify]
    C -->|reads, transcripts| M[sshfs] --> N3[helper: near end]
    N1 --> H
    N2 --> H
    N3 --> H
  end
  CT <-->|ssh stdio: framed channels| H
```

claude lists the tools as `mcp__cc__Read`, `mcp__cc__Edit` and so on. Its stdio MCP server for them
is the helper (`__helper mcp`), which answers the handshake (`initialize`, `tools/list`, the
`server/discover` probe) from the tool list sent with the run, and passes everything else, tool
calls first, to this machine's socket, so the handshake never crosses the link. On
this machine the sockets sit in the run's folder (mode 0700, see below). On the remote machine the
holder creates their ends with mode 0600 and removes them when the run ends.

Claude Code applies acceptEdits and Bash command rules to its own tools only. To cover the local
ones, claudette adds a `PreToolUse` hook to the run's settings. claude tells the hook its current
mode, so edits inside the working directories go through in acceptEdits, and `Bash(…)` allow and
deny rules, from the command line or the project's settings, hold for the local Bash. Anything else
gets claude's usual prompt, or its mode's answer (`dontAsk` refuses). The remote machine decides a
Bash call (`__helper hook`). The decision rests on the session's Bash rules alone, which never
change in a session without a host, so this machine only hears of it, and each local Bash call
costs one round trip: the call itself. Edits and reads are decided here, where path rules resolve
your files. `UserPromptSubmit`, `Stop` and permission-prompt `Notification` hooks tell claudette
whether the session is working, idle or waiting for input; claude doesn't wait on them
(`__helper notify`). Each carries the remote machine's time of sending, and this machine ignores a
status older than the one it has, since two of them can arrive out of order.

This machine's environment, git status and `CLAUDE.md` files go in `--append-system-prompt`.
Sessions are in the mounted sessions folder, as with the relay, so `claudette --continue` and
`--resume <id>` pick up sessions that T3 Code or Paseo started too.

## Sessions reaching each other

Claude Code's ListAgents and SendMessage find sessions through a registry shared by every claude of
the user (`~/.claude/sessions`). On the remote machine that would be every session there: other
local machines' on the same account, and ones started on it directly. So the built-ins stay off, and
local versions with the same names and inputs reach this machine's claudette sessions only:

```mermaid
flowchart LR
  subgraph local[This machine]
    A[claudette A] -->|ListAgents: ask every run folder's agent.sock| B[claudette B]
    A -->|SendMessage| B
  end
  subgraph mini[Remote machine]
    CB[claude B's inbox, in its run's private folder]
  end
  B -->|its holder, then claudette-inbox| CB
```

- **No registry.** Each run has a folder `claudette-<pid>-XXXXXX` in this user's runtime folder:
  the per-user temporary folder on macOS, `XDG_RUNTIME_DIR` or a private `/tmp/claudette-<uid>`
  elsewhere, the same for every process of the user however it was started. The folder holds the
  run's sockets, its `agent.sock`, and the local Bash tool's scratch files, and goes when the run
  ends. ListAgents asks every `agent.sock` that answers, so its list is always current; a folder
  whose process is gone is removed. Only this user can connect (0700, ownership checked).
- **Names.** A session is called after its project folder, or `--name`; `name [id]` tells sessions
  with the same name apart. ListAgents shows each one's project path and whether it is working, idle
  or waiting for input.
- **Delivery.** A message goes to the target's own claudette, which hands it to its holder on the
  remote machine. claude starts the helper as an MCP server with no tools (`claudette-inbox`), so
  that helper is a process of claude's own. The holder passes the message to it, and it posts the
  message into claude's inbox, in the run's private folder (`CLAUDE_CODE_TMPDIR` set to
  `/tmp/claudette-<run>.inbox`, removed when the run ends). claude takes what its own process posts
  as from itself, so the message arrives even in a session that skips permission prompts. claude
  still treats it as from another session, not typed by you: it cannot approve anything, and the
  receiving session's permissions still apply. It names the sender and how to reply.
- **`notify_when_idle`.** The target sends one notice when it next finishes a turn or ends, at once
  if it is idle.
- **Agent teams stay off.** Their teammates get Claude Code's SendMessage whatever the tool list
  says. claudette sets `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=0` in the remote environment and its
  `--settings`, which rank above your settings. Continuing a finished subagent by name, which also
  uses Claude Code's SendMessage, is not available either.
- **Background sessions are refused.** `claude agents`, `attach`, `respawn`, `stop`, `kill`, `rm`,
  `logs` and `--bg` would run sessions in Claude Code's background service on the remote machine,
  which hosts every background session of the remote user: one handed to it from a claudette
  session leaves the sandbox, and it outlives the run's sockets. Inside a session, `/bg`, `←` on an
  empty prompt and "Move to background and exit" would do the same, so claudette turns agent view
  off there (`disableAgentView` in its `--settings`, `CLAUDE_CODE_DISABLE_AGENT_VIEW` in the
  environment).

Sessions on the remote machine itself can still message a claudette session, because the remote
machine's registry lists it. A message without a sender's credentials is delivered at once, unless
the receiving session skips permission prompts. Then it waits for approval, and in a host or `-p`
session, which cannot show the approval, it is dropped after five minutes.

# Limitations

English · [简体中文](zh-CN/limitations.md)

What works differently from Claude Code running on your local machine, and what doesn't work at all.

## Where it runs

- The local machine can be macOS or Linux. Windows isn't supported.
- The remote machine can be Linux, which is supported, or macOS, which should work but is
  untested.
- The remote machine needs Claude Code 2.1.319 or later. `claudette +doctor` warns about an older
  one.

## Features that are off

- LSP, Monitor, the worktree tools and agent teams aren't available. Hosts that make their own
  worktrees, as T3 Code and Paseo do, aren't affected.
- Background sessions are refused: `claude agents`, `--bg`, `/bg`, and `←` on an empty prompt.
  Claude Code's background service would run them on the remote machine outside the sandbox. To keep
  a terminal session going without its window, run it in tmux or screen on the local machine.
- Claude can't pick a finished subagent back up by name. It starts a new one instead.

## In Claude Code's own interface

These apply when you run `claude` in a terminal. Hosts such as T3 Code and Paseo don't have them.

- The interface is drawn on the remote machine, so every keystroke and redraw crosses the network
  (see [usage](usage.md#prefer-a-host-to-claude-codes-interface)).
- The tools that run on your local machine show up as `mcp__cc__Read`, `mcp__cc__Bash` and so on.
- `/rewind` can't undo the local machine tools' edits. Use git for that.
- If you start the interface with a prompt (`claude "fix it"`), the first turn gets the local
  machine's tools only through tool search, as deferred tools. Typing the prompt into the interface
  avoids this.
- `/mcp` lists a server called `claudette-inbox`. It has no tools; it delivers messages from your
  other sessions.

## Your configuration

- Your settings, keybindings, permission rules, hooks, skills, agents, commands, output styles,
  `CLAUDE.md` files, MCP servers and enabled plugins all come from the local machine. The rest of
  `~/.claude`, and the preferences in `~/.claude.json`, aren't used.
- Onboarding and the "trust this folder" prompt belong to the remote machine. You answer them there
  once, for every local machine that connects to it.
- The remote machine's own plugins and MCP servers are never loaded.
- If a session changes your settings or keybindings, the change reaches your next session, not the
  one that's running.

## Plugins

- A plugin's MCP bundles (`.mcpb`, `.dxt`, or a URL) and its monitors run on the remote machine. Its
  LSP servers stay off, like the LSP tool.
- A sensitive plugin option you set through `claude plugin` isn't remembered.
- If the remote machine's managed settings forbid `--plugin-dir`, no plugins load.

## MCP servers

- Sign in to a server that runs on the local machine with `claude mcp login`; `/mcp` in a session
  can't do it. A server you add with `--remote` signs in through `/mcp` in a terminal session.
- In SDK hosts such as T3 Code, those servers' prompts aren't offered as slash commands. Terminal
  and `-p` sessions do offer them.
- Servers you add with `--remote` run on the remote machine inside the sandbox. They see the project
  and Claude Code's own state, and nothing else in the remote home folder. `claude mcp list` and
  `claude mcp get` check them from the remote home folder, outside the sandbox.
- Servers you add with `--remote` get no forwarded ssh agent (`SSH_AUTH_SOCK`): the remote claude
  runs without ssh's variables.
- `claude mcp serve` isn't available.
- The local machine's organization MCP policy isn't applied: `managed-mcp.json`, and
  `managedMcpServers`, `allowedMcpServers` and `deniedMcpServers` in its managed settings.
- claude.ai connectors (the ones you add at claude.ai) don't load.

## Sessions talking to each other

- ListAgents and SendMessage reach the claudette sessions on the same local machine, and only those.
- Sessions started directly on the remote machine can still message yours. If the target session
  skips permission prompts, such a message waits for approval; a host or `-p` session can't show the
  approval, so the message expires after five minutes.

## Connection and speed

- Each local tool call makes a round trip to the remote machine, and each session start takes a few
  round trips longer than a local one ([latency](latency.md)). A direct connection, such as
  Tailscale between the two machines, keeps this short.
- While the local machine sleeps or is offline, the session waits on the remote machine and carries
  on when the local machine is back.
- A session belongs to the claudette process that started it. If that process ends (a crash, a
  closed terminal, a restart), no other process can take the session over, and the remote claude
  stops after `detach_timeout`, 12 hours by default.
- A file you create, rename or delete on the local machine can take up to 10 s to show up in what
  Claude Code reads by itself: settings, skills and `@` mentions. The tools always see the current
  files.
- A change another program makes to a transcript that a session has loaded may not show up in that
  session.
- If the remote machine loses its view of your project mid-session, claudette says so, but claude
  keeps going without the project, and the session's transcript on the local machine stops at that
  point.

## Smaller differences

- On a Mac remote machine, a second session in a project that already has one works in a folder
  next to the usual one. Its transcripts still go to the same place on the local machine.
- Background Bash commands write to a file that the model reads. Hosts that show Claude Code's own
  background-task output live, as T3 Code does, see only the final result.
- Claude Code's temporary files on the remote machine go away when the session ends.
- Ctrl-Z stops claudette on the local machine and `fg` brings the interface back, but the remote
  claude is not stopped: a turn in progress carries on while the session is suspended.

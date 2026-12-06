# Startup latency

English · [简体中文](zh-CN/latency.md)

A session starts with an ssh exchange, the mounts (the project, its sessions folder, your user
content and plugins, the Claude Code folder) and claude's own startup. On a slow link each request
claude waits on is a round trip to the local machine, one after another, so claudette answers on
the remote machine whatever it can:

- **The near end of each mount** (see [design](design.md#the-near-end-of-a-mount)). What claude reads
  first from a mount comes with the run, answered from the local machine's own server, so the mounts
  come up and claude starts without a round trip. The near end keeps lookups and listings for 10 s
  and answers absent names from complete listings. It writes transcripts behind, so once it has a
  transcript's copy, claude's opens and writes of it, and its reads of what the copy holds, don't
  wait on the local machine. A resumed transcript too large for the warm start is fetched in larger
  reads than claude's own while claude first reads it.
- **Everything the run needs arrives first.** The session's settings, appended prompt, MCP
  configuration, the local tools' list and the mounts' warm starts are sent as soon as the
  connection opens, before claude starts.
- **Handshakes answered on the remote machine.** The local tools' MCP handshake (`initialize`,
  `tools/list`, the `server/discover` probe) and claudette's status hooks are answered there, and so
  is the permission decision for a Bash call, which rests on the session's Bash rules alone.
- **The shared ssh connection.** Sessions open their channel on one shared connection
  (`ControlMaster`, kept 10 minutes), and everything a session carries rides that channel through
  the helper.
- **The cached helper.** The first session copies claudette's binary to the remote machine (about 9
  to 10 MB, once per version); later sessions find it in `~/.claudette/bin`.

These cost round trips: opening the run's channel (ssh starts the remote command, then sends its
stdin a round trip later), each local tool call, an edit's permission decision (path rules resolve
the local machine's files), reads beyond the warm start, and the end of a session, which waits for
the local machine to confirm the transcript's last writes.

## Measured

All figures come from one machine: claudette on macOS against the playground container
(`tests/docker/playground.yaml`) over ssh on 127.0.0.1, with Claude Code talking to the mock API
with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` and a clean home folder. Each figure is the median
of five to seven runs. "Plain claude" runs the same Claude Code on the container over the same
shared ssh connection, without claudette.

| | Plain claude | claudette |
|---|---|---|
| `claude -p hi`, to exit | 0.18 s | 0.53 s |
| `claude -p` with 10 Bash calls, to exit | 0.29 s | 0.76 s |
| stream-json session: start to `initialize` answered | 0.12 s | 0.22 s |
| stream-json session: a turn without tools | 0.01 to 0.05 s | 0.01 to 0.06 s |
| stream-json session: a turn with 10 Bash calls | 0.12 s | 0.22 s |
| interface: first screen | 0.19 s | 0.33 s |
| interface: keystroke to redraw | 16 ms | 7 ms |

Claude Code's own background traffic costs more than claudette does. On a machine with internet
access, plain `claude -p hi` takes about 1.1 s with it and 0.18 s without; telemetry is most of it
(`DISABLE_TELEMETRY=1` alone brings it to 0.5 s). claudette passes Claude Code's variables to the
remote claude, so `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` set on the local machine applies to
every session.

### On a slow link: 500 ms round trip, 10 Mbit/s

This uses the same setup, with every byte to the remote machine held 250 ms each way and the link
limited to 10 Mbit/s by an ssh `ProxyCommand` relay. Each figure is the median of three to five
runs. Opening a command over the shared connection and seeing it exit takes two round trips, 1.04 s.

| | Plain claude | claudette |
|---|---|---|
| `claude -p hi`, to exit | 1.67 s | 3.05 s |
| `claude -p hi` with one user skill, to exit | | 3.13 s |
| `claude -p hi` with 100 user skills (400 KB), to exit | | 3.25 s |
| `claude -p hi` with 300 user skills (2.3 MB), to exit | | 5.27 s |
| `claude -p` with 3 Bash calls, to exit | 1.71 s | 4.74 s |
| stream-json session: start to `initialize` answered | 1.58 s | 2.15 s |
| stream-json session: first turn without tools | 0.58 s | 0.69 s |
| stream-json session: later turn without tools | 0.54 s | 0.55 s |
| stream-json session: a turn with 3 Bash calls | 0.59 s | 2.19 s |
| stream-json session: closing | 0.54 s | 1.30 s |
| stream-json session resuming a 10.9 MB transcript: start to the result of a first turn with one Bash call | | 22.6 s |
| interface: first screen | 1.19 s | 1.83 s |
| interface: keystroke to redraw | 534 ms | 527 ms |

The first run of a new version also copies the helper over, about 10 s at this speed.

Of the 3.05 s for `-p hi`:

- ssh takes 0.8 s to open the run's channel and start the helper, as for any command.
- The run's data reaches the helper 0.5 s later: ssh sends a command's stdin only once the command
  has started.
- Setup on the remote machine takes 20 ms: the mounts come up from their warm starts.
- claude's startup and the turn take 0.7 s, as without claudette; its answer reaches the local
  machine at about 2.4 s.
- Waiting for the local machine to confirm the transcript's last writes and for the exit code to
  come back takes 0.55 s.

Each local tool call costs one round trip, the call itself: a Bash call's permission is decided on
the remote machine, and its transcript lines are written behind. An edit costs one more, for its
permission decision on the local machine.

pub mod builds;
pub mod config;
pub mod holder;
pub mod near;
pub mod reclaim;

use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;

use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::{SigHandler, Signal};
use serde_json::{Map, Value, json};

pub fn control_path(run: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/claudette-{run}.holder"))
}

pub fn relay_path(run: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/claudette-{run}.relay"))
}

pub const HELPER_ENV: &str = "CLAUDETTE_HELPER";

pub fn relay_command(socket: &str) -> String {
    format!("\"${HELPER_ENV}\" __helper relay {}", crate::ssh::shell_quote(socket))
}

pub const INBOX_SERVER: &str = "claudette-inbox";

pub fn inbox_server(run: &str) -> Map<String, Value> {
    let mut server = Map::new();
    server.insert("type".into(), json!("stdio"));
    server.insert("command".into(), json!("sh"));
    server.insert("args".into(), json!(["-c", format!("exec \"${HELPER_ENV}\" __helper inbox {run}")]));
    server
}

pub fn main(args: &[String]) -> i32 {
    forget_ssh_session();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("version"), _) => {
            println!("{}", crate::VERSION);
            0
        }
        (Some("connect"), Some(run)) if valid_run(run) => runtime.block_on(holder::connect(run, args.iter().any(|a| a == "--spawn"))),
        (Some("hold"), Some(run)) if valid_run(run) => runtime.block_on(holder::hold(run)),
        (Some("inbox"), Some(run)) if valid_run(run) => runtime.block_on(holder::inbox(run)),
        (Some("mcp"), Some(socket)) if args.len() == 3 => runtime.block_on(holder::mcp(socket, &args[2])),
        (Some("notify"), Some(socket)) if args.len() == 2 => runtime.block_on(holder::notify(socket)),
        (Some("hook"), Some(rules)) if args.len() == 3 => runtime.block_on(holder::hook(rules, &args[2])),
        (Some("config"), _) => runtime.block_on(config::serve(&args[1..])),
        (Some("probe"), None) => runtime.block_on(probe()),
        (Some("prune"), None) => builds::prune(),
        (Some("run"), Some(_)) => outlive(&args[1..]),
        (Some("claim"), None) => match std::io::stdin().as_fd().try_clone_to_owned().ok().and_then(claim) {
            Some(held_by_the_caller) => {
                std::mem::forget(held_by_the_caller);
                0
            }
            None => 1,
        },
        (Some("open"), Some(socket)) if args.len() <= 3 && !args.get(2).is_some_and(|url| url.contains('\n')) => {
            runtime.block_on(viahost::gate::open(std::path::Path::new(socket), args.get(2).map(String::as_str), "claudette"))
        }
        (Some("copy"), Some(socket)) if args.len() == 2 => runtime.block_on(desktop(socket, "copy", true)),
        (Some("paste"), Some(socket)) if args.len() == 2 => runtime.block_on(desktop(socket, "paste", false)),
        (Some("relay"), Some(socket)) if args.len() == 2 => relay(socket),
        (Some("sftp"), _) => runtime.block_on(near::serve(&args[1..])),
        _ => {
            eprintln!("claudette: unknown helper command");
            2
        }
    }
}

fn forget_ssh_session() {
    for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(|n| n.starts_with("SSH_"))) {
        unsafe { std::env::remove_var(name) };
    }
}

fn claim(folder: OwnedFd) -> Option<Flock<OwnedFd>> {
    Flock::lock(folder, FlockArg::LockExclusiveNonblock).ok()
}

pub fn outlive_prefix() -> String {
    format!("${{{HELPER_ENV}:+\"${HELPER_ENV}\" __helper run}}")
}

const ENDING_SIGNALS: [Signal; 4] = [Signal::SIGHUP, Signal::SIGINT, Signal::SIGQUIT, Signal::SIGTERM];

fn outlive(command: &[String]) -> i32 {
    for signal in ENDING_SIGNALS {
        let _ = unsafe { nix::sys::signal::signal(signal, SigHandler::SigIgn) };
    }
    match status_of(command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("claudette: could not start {}: {e}", command[0]);
            127
        }
    }
}

fn status_of(command: &[String]) -> std::io::Result<i32> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let mut child = std::process::Command::new(&command[0]);
    child.args(&command[1..]);
    unsafe {
        child.pre_exec(|| {
            for signal in ENDING_SIGNALS {
                nix::sys::signal::signal(signal, SigHandler::SigDfl).map_err(std::io::Error::from)?;
            }
            Ok(())
        });
    }
    let status = child.status()?;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

fn relay(socket: &str) -> i32 {
    use std::io::{Read, Write};
    let Ok(mut conn) = std::os::unix::net::UnixStream::connect(socket) else {
        eprintln!("claudette: the session's link to the local machine is gone");
        return 1;
    };
    let Ok(mut send) = conn.try_clone() else { return 1 };
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut send);
        let _ = send.shutdown(std::net::Shutdown::Write);
    });
    let mut out = std::io::stdout().lock();
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match conn.read(&mut buf) {
            Ok(0) => return 0,
            Ok(n) if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_ok() => {}
            _ => return 1,
        }
    }
}

async fn probe() -> i32 {
    use tokio::io::AsyncReadExt;
    let mut input = String::new();
    if tokio::io::stdin().read_to_string(&mut input).await.is_err() {
        return 1;
    }
    let Ok(Value::Object(servers)) = serde_json::from_str::<Value>(&input) else { return 1 };
    let launch = crate::mcp::bridge::Launch::new(&crate::config::home(), &[], crate::mcp::Source::User);
    let checks = servers.iter().filter_map(|(name, config)| Some((name, config.as_object()?))).map(|(name, config)| {
        let launch = &launch;
        async move { (name.clone(), crate::mcp::bridge::probe(name, config, launch).await.to_json()) }
    });
    let results: Map<String, Value> = futures_util::future::join_all(checks).await.into_iter().collect();
    println!("{}", Value::Object(results));
    0
}

async fn desktop(socket: &str, request: &str, send_stdin: bool) -> i32 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(mut conn) = tokio::net::UnixStream::connect(socket).await else {
        eprintln!("claudette: the session's link to the local machine is gone");
        return 1;
    };
    let mut reply = Vec::new();
    let sent = async {
        conn.write_all(format!("{request}\n").as_bytes()).await?;
        if send_stdin {
            tokio::io::copy(&mut tokio::io::stdin(), &mut conn).await?;
        }
        conn.shutdown().await?;
        conn.read_to_end(&mut reply).await
    };
    if sent.await.is_err() {
        eprintln!("claudette: the local machine did not answer");
        return 1;
    }
    let newline = reply.iter().position(|&b| b == b'\n').unwrap_or(reply.len());
    let (status, body) = (String::from_utf8_lossy(&reply[..newline]), reply.get(newline + 1..).unwrap_or_default());
    match status.strip_prefix("error: ") {
        None if status == "ok" => {
            use std::io::Write;
            let mut out = std::io::stdout();
            i32::from(out.write_all(body).and_then(|()| out.flush()).is_err())
        }
        Some(error) => {
            eprintln!("claudette: {error}");
            1
        }
        None => 1,
    }
}

fn valid_run(run: &str) -> bool {
    run.len() == 16 && run.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_ids_are_checked() {
        assert!(valid_run("0123456789abcdef"));
        assert!(!valid_run("../../etc/passwd"));
    }

    #[test]
    fn a_folder_is_claimed_by_one_holder_until_it_lets_go() {
        let dir = std::env::temp_dir().join(format!("ct-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let open = || OwnedFd::from(std::fs::File::open(&dir).unwrap());
        let first = claim(open()).expect("the first claim holds");
        assert!(claim(open()).is_none());
        drop(first);
        assert!(claim(open()).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_command_ended_by_a_signal_comes_back_as_an_exit_status() {
        let sh = |script: &str| status_of(&["sh".into(), "-c".into(), script.into()]).unwrap();
        assert_eq!(sh("exit 7"), 7);
        assert_eq!(sh("kill -TERM $$"), 143);
        assert_eq!(sh("kill -HUP $$"), 129);
    }
}

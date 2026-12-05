use std::path::Path;
use std::process::Stdio;

use anyhow::bail;
use tokio::process::Command;

use crate::config::Config;
use crate::ssh::{ALL_NEEDS, Need, claude_command, requirement_probe};
use crate::VERSION;
use crate::mount::workdir;
use crate::run::exit_code;
use crate::text::{text, width};
use crate::update::version_tuple;

const TESTED_CLAUDE: &str = "2.1.319";

const USAGE_EN: &str = "Usage:
  claudette [claude arguments]    run claude; its tools work in this folder
  claudette mcp add --remote ...  add an MCP server that runs on the remote machine
{own}

Settings: ~/.config/claudette/config.toml
Docs: https://github.com/oshinop/claudette/blob/main/docs/usage.md";

const USAGE_ZH: &str = "用法：
  claudette [claude 参数]         运行 claude；它的工具在当前文件夹中工作
  claudette mcp add --remote ...  添加在远程机器上运行的 MCP 服务器
{own}

设置：~/.config/claudette/config.toml
文档：https://github.com/oshinop/claudette/blob/main/docs/zh-CN/usage.md";

pub fn see_help(prefix: &str) -> String {
    format!("see `claudette {prefix}help`")
}

fn usage(prefix: &str) -> String {
    let own = [
        ("setup", text!("choose the remote machine and where its links open", "选择远程机器，以及它的链接在哪里打开")),
        ("browser [url]", text!("open a browser that goes online through the remote machine", "打开经由远程机器联网的浏览器")),
        ("doctor", text!("check ssh, the remote machine and the browser for its links", "检查 ssh、远程机器和打开其链接的浏览器")),
        ("update [version]", text!("install the latest release, or the one named", "安装最新版本，或指定的版本")),
        ("version", text!("print claudette's version", "显示 claudette 的版本")),
    ]
        .map(|(name, what)| format!("  {:<32}{what}", format!("claudette {prefix}{name}")))
        .join("\n");
    text!(USAGE_EN, USAGE_ZH).replace("{own}", &own)
}

fn row(mark: &str, label: &str, value: impl std::fmt::Display) {
    let line = format!("{mark} {label}{} {value}", " ".repeat(10usize.saturating_sub(width(label))));
    println!("{}", line.trim_end());
}

pub async fn run(command: &str, args: &[String], prefix: &str, cwd: &Path) -> anyhow::Result<i32> {
    if command == "update" {
        anyhow::ensure!(args.len() <= 1, "`{prefix}update` takes at most a version; {}", see_help(prefix));
        return crate::update::update(args.first().map(String::as_str), prefix).await;
    }
    let notice = std::io::IsTerminal::is_terminal(&std::io::stderr()).then(|| tokio::spawn(crate::update::notice(prefix.to_owned())));
    let code = match command {
        "" | "help" => {
            println!("claudette {VERSION}\n\n{}", usage(prefix));
            0
        }
        "version" => {
            println!("{VERSION}");
            0
        }
        "doctor" => {
            let config = Config::load()?;
            crate::log::open(config.log_file.clone());
            doctor(&config, prefix, cwd).await?
        }
        "setup" => match args {
            [] => crate::setup::setup(prefix, false).await?,
            [flag] if flag == "--unanswered" => crate::setup::setup(prefix, true).await?,
            _ => bail!("`{prefix}setup` takes no arguments; {}", see_help(prefix)),
        },
        "browser" => {
            anyhow::ensure!(args.len() <= 1, "`{prefix}browser` takes at most a URL; {}", see_help(prefix));
            let config = Config::load()?;
            crate::log::open(config.log_file.clone());
            crate::run::browse(&config, args.first().map(String::as_str), prefix).await?
        }
        other => bail!("unknown command `{prefix}{other}`; {}", see_help(prefix)),
    };
    if let Some(notice) = notice
        && let Ok(Ok(Some(line))) = tokio::time::timeout(crate::update::CHECK_TIMEOUT, notice).await
    {
        eprintln!("\n{line}");
    }
    Ok(code)
}

async fn doctor(config: &Config, prefix: &str, cwd: &Path) -> anyhow::Result<i32> {
    println!("claudette {VERSION}");
    row(" ", "host", &config.host);
    row(" ", "ssh", config.ssh.join(" "));
    let host = &config.host;
    let ssh = |command: String| Command::new(&config.ssh[0]).args(&config.ssh[1..]).args(["-o", "BatchMode=yes", "-T", host]).arg(command).stdin(Stdio::null()).output();
    let out = ssh(requirement_probe(config)).await?;
    if !out.status.success() {
        row("✗", "ssh", text!(format!("couldn't reach {host} (exit {})", exit_code(out.status)), format!("无法连接 {host}（退出码 {}）", exit_code(out.status))));
        for line in String::from_utf8_lossy(&out.stderr).trim().lines() {
            println!("  {line}");
        }
        println!(
            "  {}",
            text!(
                format!("Check that `ssh -o BatchMode=yes {host} true` works without asking for anything."),
                format!("请确认 `ssh -o BatchMode=yes {host} true` 无需任何输入即可运行。"),
            )
        );
        return Ok(1);
    }
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    let has = |need: Need| {
        let index = ALL_NEEDS.iter().position(|n| *n == need).expect("a listed need");
        report.lines().any(|line| line == format!("{index} yes"))
    };
    let mut code = 0;
    let missing = |need: Need, label: &str| {
        let why = need.why();
        row("✗", label, text!(format!("missing: {why}"), format!("缺少：{why}")));
    };
    if has(Need::Claude) {
        let out = ssh(claude_command(config, &workdir::enter(cwd), &["--version".to_owned()])).await?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let version = regex::Regex::new(r"\d+\.\d+\.\d+").expect("valid pattern").find(&text).map(|m| m.as_str().to_owned());
        match version {
            _ if !out.status.success() => {
                let exit = exit_code(out.status);
                row("✗", "claude", text!(format!("didn't start (exit {exit})"), format!("无法启动（退出码 {exit}）")));
                for line in String::from_utf8_lossy(&out.stderr).trim().lines() {
                    println!("  {line}");
                }
                code = 1;
            }
            Some(version) if version_tuple(&version) < version_tuple(TESTED_CLAUDE) => row(
                "!",
                "claude",
                text!(format!("{text}, older than {TESTED_CLAUDE}, which claudette is tested with"), format!("{text}，低于 claudette 测试过的 {TESTED_CLAUDE}")),
            ),
            _ => row("✓", "claude", &text),
        }
    } else {
        missing(Need::Claude, "claude");
        code = 1;
    }
    for need in [Need::Sshfs, Need::Pgrep] {
        let name = need.name(config);
        if has(need) {
            row("✓", &name, "");
        } else {
            missing(need, &name);
            code = 1;
        }
    }
    let sandbox = text!("sandbox", "沙箱");
    if has(Need::Sandbox) {
        row("✓", sandbox, if report.lines().any(|line| line == "bwrap") { "bubblewrap" } else { "sandbox-exec" });
    } else {
        missing(Need::Sandbox, sandbox);
        code = 1;
    }
    let helper = text!("helper", "辅助程序");
    match crate::tunnel::check_helper(config).await {
        Ok(version) => row("✓", helper, version),
        Err(e) => {
            row("✗", helper, text!(format!("failed: {e:#}"), format!("失败：{e:#}")));
            code = 1;
        }
    }
    let links = text!("links", "链接");
    match (config.browser, viahost::camoufox::find(&crate::run::browser_store().dir)) {
        (Some(crate::config::Browser::Managed), Some(found)) => {
            let version = found.version().unwrap_or_default();
            row("✓", links, text!(format!("open here in claudette's managed browser (Camoufox {version})"), format!("在本机用 claudette 的托管浏览器（Camoufox {version}）打开")));
        }
        (Some(crate::config::Browser::Managed), None) => {
            row("✗", links, text!(format!("claudette's managed browser isn't downloaded or is out of date; run `claudette {prefix}setup`"), format!("claudette 的托管浏览器尚未下载或已过时；请运行 `claudette {prefix}setup`")));
            code = 1;
        }
        (Some(crate::config::Browser::Installed), _) => match viahost::default_browser() {
            Ok(name) => row(
                "!",
                links,
                text!(
                    format!("open here in {name}, where websites may recognize you; `claudette {prefix}setup` can switch to the managed browser"),
                    format!("在本机用 {name} 打开，网站可能认出你；`claudette {prefix}setup` 可以改用托管浏览器"),
                ),
            ),
            Err(e) => {
                row("✗", links, text!(format!("{e}; `claudette {prefix}setup` can switch to the managed browser"), format!("{e}；`claudette {prefix}setup` 可以改用托管浏览器")));
                code = 1;
            }
        },
        (None, _) => row(" ", links, text!(format!("left to the remote machine; `claudette {prefix}setup` can change that"), format!("交给远程机器处理；可用 `claudette {prefix}setup` 更改"))),
    }
    Ok(code)
}

use std::collections::BTreeMap;

use crate::config::Config;
use crate::text::text;

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

const FAMILIES: [&str; 6] = ["ANTHROPIC_", "CLAUDE_", "DISABLE_", "ENABLE_", "MCP_", "VERTEX_REGION_"];
const OUTSIDE_FAMILIES: [&str; 10] = [
    "API_FORCE_IDLE_TIMEOUT",
    "API_TIMEOUT_MS",
    "DO_NOT_TRACK",
    "FORCE_PROMPT_CACHING_5M",
    "MAX_MCP_OUTPUT_TOKENS",
    "MAX_STRUCTURED_OUTPUT_RETRIES",
    "MAX_THINKING_TOKENS",
    "SLASH_COMMAND_TOOL_CHAR_BUDGET",
    "TASK_MAX_OUTPUT_LENGTH",
    "USE_BUILTIN_RIPGREP",
];

const CLAUDE_SECRETS: [&str; 10] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "MCP_CLIENT_SECRET",
];

const LOCAL_PATHS: [&str; 16] = [
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_TMPDIR",
    "CLAUDE_CODE_SHELL",
    "CLAUDE_CODE_GIT_BASH_PATH",
    "CLAUDE_CODE_PROJECT_DIR_NAME",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
    "CLAUDE_CODE_DEBUG_LOGS_DIR",
    "CLAUDE_CODE_PLUGIN_CACHE_DIR",
    "CLAUDE_CODE_PLUGIN_DIRS",
    "CLAUDE_CODE_PLUGIN_SEED_DIR",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CLIENT_PRESENCE_FILE",
    "CLAUDE_ENV_FILE",
    "CLAUDE_JOB_DIR",
];

const SET_BY_CLAUDE: [&str; 8] = [
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_REMOTE",
    "CLAUDE_CODE_REMOTE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_TOKEN",
];

pub fn is_credential(name: &str) -> bool {
    ["_KEY", "_TOKEN", "_SECRET", "_PASSPHRASE", "_PASSWORD"].iter().any(|s| name.ends_with(s)) || CLAUDE_SECRETS.contains(&name)
}

pub fn machine_bound(name: &str) -> bool {
    LOCAL_PATHS.contains(&name) || SET_BY_CLAUDE.contains(&name) || (is_credential(name) && !CLAUDE_SECRETS.contains(&name))
}

pub fn forwarded_env<'a>(env: impl IntoIterator<Item = (String, String)>, extra: &'a [String], claude_env: bool) -> BTreeMap<String, String> {
    let claude_owned = |key: &str| (FAMILIES.iter().any(|f| key.starts_with(f)) || OUTSIDE_FAMILIES.contains(&key) || CLAUDE_SECRETS.contains(&key)) && !machine_bound(key);
    env.into_iter().filter(|(key, _)| extra.iter().any(|e| e == key) || (claude_env && claude_owned(key))).collect()
}

const REMOTE_PATH: &str = r#"PATH="$HOME/.local/bin:$PATH""#;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Need {
    Claude,
    Sshfs,
    Sandbox,
    Pgrep,
}

pub const ALL_NEEDS: [Need; 4] = [Need::Claude, Need::Sshfs, Need::Sandbox, Need::Pgrep];
pub const MOUNT_NEEDS: &[Need] = &[Need::Sshfs, Need::Sandbox, Need::Pgrep];
pub const STORE_NEEDS: &[Need] = &[Need::Sshfs, Need::Pgrep];

impl Need {
    pub fn name(self, config: &Config) -> String {
        match self {
            Need::Claude => config.remote_claude.clone(),
            Need::Sshfs => "sshfs".into(),
            Need::Sandbox => "bubblewrap (bwrap)".into(),
            Need::Pgrep => "pgrep".into(),
        }
    }

    pub fn test(self, config: &Config) -> String {
        let has = |c: &str| format!("command -v {} >/dev/null 2>&1", shell_quote(c));
        match self {
            Need::Claude => has(&config.remote_claude),
            Need::Sshfs => has("sshfs"),
            Need::Sandbox => format!("{{ {} || {}; }}", has("bwrap"), has("sandbox-exec")),
            Need::Pgrep => has("pgrep"),
        }
    }

    pub fn why(self) -> String {
        match self {
            Need::Claude => text!("the Claude Code that runs your sessions; set `remote_claude` if it is installed elsewhere".to_owned(), "运行你的会话的 Claude Code；如果它装在别处，请设置 `remote_claude`".to_owned()),
            Need::Sshfs => text!("claudette mounts your project with it".to_owned(), "claudette 用它挂载你的项目".to_owned()),
            Need::Sandbox => text!("claude only runs inside a sandbox, which is bubblewrap (bwrap) on Linux and sandbox-exec on macOS".to_owned(), "claude 只在沙箱中运行：Linux 上为 bubblewrap（bwrap），macOS 上为 sandbox-exec".to_owned()),
            Need::Pgrep => text!("claudette watches each mount's server with it, so a mount whose server dies can't hang claude".to_owned(), "claudette 用它盯住每个挂载的服务进程，服务进程退出时挂载不会让 claude 卡住".to_owned()),
        }
    }
}

fn requirement_check(config: &Config, needs: &[Need]) -> String {
    let prefix = crate::config::prefix().unwrap_or_else(|_| "+".into());
    let sep = text!(", ", "、");
    let tests: String = [Need::Claude].iter().chain(needs).map(|need| format!("{} || M=\"$M\"{}{}\n", need.test(config), shell_quote(sep), shell_quote(&need.name(config)))).collect();
    let (before, after) = text!(
        ("claudette: the remote machine is missing ".to_owned(), format!(". `claudette {prefix}doctor` shows what each is for.")),
        ("claudette：远程机器缺少 ".to_owned(), format!("。`claudette {prefix}doctor` 会说明每一项的用途。")),
    );
    format!("M=\n{tests}[ -z \"$M\" ] || {{ printf '%s%s%s\\n' {} \"${{M#{sep}}}\" {} >&2; exit 1; }}", shell_quote(&before), shell_quote(&after))
}

pub fn requirement_probe(config: &Config) -> String {
    let lines: String = ALL_NEEDS.iter().enumerate().map(|(i, need)| format!("if {}; then echo '{i} yes'; else echo '{i} no'; fi\n", need.test(config))).collect();
    format!("{REMOTE_PATH}\n{lines}command -v bwrap >/dev/null 2>&1 && echo bwrap; true")
}

#[derive(Default)]
pub struct Script {
    pub setup: String,
    pub cleanup: String,
    pub needs: &'static [Need],
}

pub fn claude_command(config: &Config, script: &Script, args: &[String]) -> String {
    let mut run = vec![shell_quote(&config.remote_claude)];
    run.extend(args.iter().map(|a| shell_quote(a)));
    with_setup(&requirement_check(config, script.needs), script, &run.join(" "))
}

pub fn helper_command(script: &Script, run: &str) -> String {
    with_setup("", script, run)
}

fn with_setup(check: &str, script: &Script, run: &str) -> String {
    let setup = &script.setup;
    if script.cleanup.is_empty() {
        return format!("{REMOTE_PATH}\n{check}\nset --\n{setup}\nexec \"$@\" {run}");
    }
    let traps = format!("trap {} EXIT\ntrap 'exit 129' HUP\ntrap 'exit 130' INT\ntrap 'exit 143' TERM", shell_quote(&script.cleanup));
    format!("{REMOTE_PATH}\n{check}\n{traps}\nset --\n{setup}\n\"$@\" {run}")
}

pub fn ssh_argv(config: &Config, command: &str, tty: bool) -> Vec<String> {
    let mut argv = config.ssh.clone();
    argv.push(if tty { "-t" } else { "-T" }.into());
    argv.push(config.host.clone());
    argv.push(command.into());
    argv
}

pub fn failure_hint(config: &Config, status: std::process::ExitStatus) -> String {
    if status.code() != Some(255) {
        return String::new();
    }
    text!(
        format!("\nCheck that `ssh -o BatchMode=yes {} true` works without asking for anything.", config.host),
        format!("\n请确认 `ssh -o BatchMode=yes {} true` 无需任何输入即可运行。", config.host),
    )
}

pub struct SocketForward {
    pub remote: String,
    pub local: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn config(remote_claude: &str, ssh: &[&str]) -> Config {
        Config {
            host: "h".into(),
            ssh: ssh.iter().map(|s| (*s).to_owned()).collect(),
            remote_claude: remote_claude.into(),
            forward_env: vec![],
            forward_claude_env: true,
            log_file: None,
            detach_timeout: 60,
            browser: None,
        }
    }

    fn run_sh(command: &str, home: &std::path::Path) -> (i32, String) {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .env_clear()
            .env("HOME", home)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .output()
            .expect("sh runs");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn arguments_reach_the_remote_claude_intact() {
        let home = tempdir();
        let fake = home.join("fake-claude");
        std::fs::write(&fake, "#!/bin/sh\nfor a in \"$@\"; do printf '<%s>\\n' \"$a\"; done\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let tricky: Vec<String> = [r#"it's "quoted""#, "$HOME", "a b", "`date`", r#"{"json":true}"#].iter().map(|s| (*s).to_owned()).collect();
        let (code, out) = run_sh(&claude_command(&config(fake.to_str().unwrap(), &["ssh"]), &Script::default(), &tricky), &home);
        assert_eq!(code, 0);
        let expected: Vec<String> = tricky.iter().map(|a| format!("<{a}>")).collect();
        assert_eq!(out.trim_end().split('\n').map(str::to_owned).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn cleanup_runs_after_claude_exits_and_its_status_survives() {
        let home = tempdir();
        let fake = home.join("fake-claude");
        std::fs::write(&fake, "#!/bin/sh\nexit 7\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let marker = home.join("it's here");
        std::fs::write(&marker, "").unwrap();
        let cleanup = format!("rm -f -- {}", shell_quote(marker.to_str().unwrap()));
        let script = Script { setup: String::new(), cleanup, ..Script::default() };
        let (code, _) = run_sh(&claude_command(&config(fake.to_str().unwrap(), &["ssh"]), &script, &[]), &home);
        assert_eq!(code, 7);
        assert!(!marker.exists());
    }

    #[test]
    fn a_session_starts_nothing_and_names_every_missing_requirement() {
        let home = tempdir();
        let ran = home.join("claude-ran");
        let fake = home.join("fake-claude");
        std::fs::write(&fake, format!("#!/bin/sh\ntouch {}\n", shell_quote(ran.to_str().unwrap()))).unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let empty = home.join("empty-path");
        std::fs::create_dir(&empty).unwrap();
        let config = config(fake.to_str().unwrap(), &["ssh"]);
        let script = Script { needs: MOUNT_NEEDS, ..Script::default() };
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(claude_command(&config, &script, &[])).env_clear().env("HOME", &home).env("PATH", &empty).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("sshfs, bubblewrap (bwrap)"), "{stderr}");
        assert!(!ran.exists());

        let missing_claude = Config { remote_claude: "no-such-claude".into(), ..config };
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(claude_command(&missing_claude, &Script::default(), &[])).env_clear().env("HOME", &home).env("PATH", &empty).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("no-such-claude"));
    }

    #[test]
    fn a_remote_without_pgrep_starts_no_session_whose_mounts_it_could_not_watch() {
        let home = tempdir();
        let ran = home.join("claude-ran");
        let fake = home.join("fake-claude");
        std::fs::write(&fake, format!("#!/bin/sh\ntouch {}\n", shell_quote(ran.to_str().unwrap()))).unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let bin = home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        for tool in ["sshfs", "bwrap"] {
            std::fs::write(bin.join(tool), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(bin.join(tool), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let config = config(fake.to_str().unwrap(), &["ssh"]);
        for needs in [MOUNT_NEEDS, STORE_NEEDS] {
            let script = Script { needs, ..Script::default() };
            let out = std::process::Command::new("/bin/sh").arg("-c").arg(claude_command(&config, &script, &[])).env_clear().env("HOME", &home).env("PATH", &bin).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("missing pgrep"), "{stderr}");
            assert!(!ran.exists());
        }
    }

    #[test]
    fn claude_codes_variables_credentials_and_provider_go_but_this_machines_paths_and_session_stay() {
        let env = [
            ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
            ("ENABLE_TOOL_SEARCH", "false"),
            ("ANTHROPIC_MODEL", "claude-opus-5-5"),
            ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "50"),
            ("DO_NOT_TRACK", "1"),
            ("ANTHROPIC_API_KEY", "sk-secret"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth-secret"),
            ("AWS_BEARER_TOKEN_BEDROCK", "bedrock-secret"),
            ("ANTHROPIC_BASE_URL", "https://proxy"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("VERTEX_REGION_CLAUDE_5_SONNET", "europe-west1"),
            ("CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR", "1"),
            ("MCP_GITHUB_TOKEN", "ghp-for-a-server"),
            ("CLAUDE_CONFIG_DIR", "/Users/me/.claude-work"),
            ("CLAUDE_CODE_TMPDIR", "/Users/me/tmp"),
            ("CLAUDE_CODE_SESSION_ID", "parent-session"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "parent-token"),
            ("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "for-a-key-file-here"),
            ("HOME", "/Users/me"),
            ("GITHUB_TOKEN", "ghp-secret"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        let kept = forwarded_env(env.clone(), &[], true);
        assert_eq!(
            kept.keys().collect::<Vec<_>>(),
            [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_MODEL",
                "AWS_BEARER_TOKEN_BEDROCK",
                "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
                "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR",
                "CLAUDE_CODE_ENTRYPOINT",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_USE_BEDROCK",
                "DO_NOT_TRACK",
                "ENABLE_TOOL_SEARCH",
                "VERTEX_REGION_CLAUDE_5_SONNET",
            ]
        );
        assert!(forwarded_env(env.clone(), &["GITHUB_TOKEN".into()], true).contains_key("GITHUB_TOKEN"));
        assert_eq!(forwarded_env(env, &["ANTHROPIC_MODEL".into()], false).keys().collect::<Vec<_>>(), ["ANTHROPIC_MODEL"]);
    }

    pub(crate) fn tempdir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ct-test-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn rand_suffix() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64);
        h.finish()
    }
}

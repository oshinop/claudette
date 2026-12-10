use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;

pub const ORPHAN_AGE: Duration = Duration::from_secs(60);
const TERM_GRACE: Duration = Duration::from_secs(2);
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
const PS: &[&str] = &["-A", "-ww", "-o", "pid=,ppid=,pgid=,uid=,etime=,command="];

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub uid: u32,
    pub age: Duration,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mounted {
    pub point: String,
    pub owner: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub kill: Vec<i32>,
    pub unmount: Vec<String>,
}

pub struct Me {
    pub uid: u32,
    pub name: String,
    pub home: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Server {
    Sshfs,
    Nfs,
}

fn elapsed(text: &str) -> Option<Duration> {
    let (days, clock) = match text.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, text),
    };
    let mut secs = 0u64;
    for part in clock.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(Duration::from_secs(days * 86400 + secs))
}

pub fn parse_ps(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut field = || {
                let end = rest.find(char::is_whitespace)?;
                let (value, after) = rest.split_at(end);
                rest = after.trim_start();
                Some(value)
            };
            let (pid, ppid, pgid, uid, age) = (field()?.parse().ok()?, field()?.parse().ok()?, field()?.parse().ok()?, field()?.parse().ok()?, elapsed(field()?)?);
            Some(Proc { pid, ppid, pgid, uid, age, command: rest.to_owned() })
        })
        .collect()
}

pub fn parse_mounts(text: &str) -> Vec<Mounted> {
    text.lines()
        .filter_map(|line| {
            let (source, rest) = line.split_once(" on ")?;
            if let Some((point, options)) = rest.split_once(" type fuse.sshfs ") {
                let owner = options.split([',', '(', ')']).find_map(|o| o.strip_prefix("user_id="))?.to_owned();
                return Some(Mounted { point: point.to_owned(), owner });
            }
            let (point, options) = rest.rsplit_once(" (")?;
            let kind = options.split(", ").next()?;
            if !(source.starts_with("fuse-t:") || kind == "macfuse") {
                return None;
            }
            let owner = options.trim_end_matches(')').rsplit_once("mounted by ")?.1.to_owned();
            Some(Mounted { point: point.to_owned(), owner })
        })
        .collect()
}

fn ours(point: &str, home: &str) -> bool {
    static RUN: OnceLock<Regex> = OnceLock::new();
    let run = RUN.get_or_init(|| Regex::new(r"^(?:/private)?/tmp/claudette-[0-9a-f]{16}\.[a-z]+$").expect("valid pattern"));
    if run.is_match(point) {
        return true;
    }
    let Some(inside) = point.strip_prefix(home).and_then(|p| p.strip_prefix(&format!("/{}/", crate::mount::workdir::ROOT))) else { return false };
    let mut parts = inside.split('/');
    matches!((parts.next(), parts.next(), parts.next()), (Some(m), Some(n), None) if !m.is_empty() && !n.is_empty() && !n.starts_with('.'))
}

fn served(proc: &Proc) -> Option<(Server, &str)> {
    let program = proc.command.split(' ').next()?.rsplit('/').next()?;
    if program == "sshfs" {
        let mut words = proc.command.split(' ');
        let passive = words.by_ref().skip_while(|w| *w != "-o").nth(1)?.split(',').any(|o| o == "slave" || o == "passive");
        let point = proc.command.split_once(" :/ ")?.1;
        return passive.then_some((Server::Sshfs, point));
    }
    if program.starts_with("go-nfsv4") {
        let after = proc.command.split_once(" --volname ")?.1;
        return Some((Server::Nfs, after.split_once(' ')?.1));
    }
    None
}

fn owned(mount: &Mounted, me: &Me) -> bool {
    mount.owner == me.name || mount.owner == me.uid.to_string()
}

pub fn plan(procs: &[Proc], mounts: &[Mounted], me: &Me, group: Option<i32>) -> Plan {
    let mine: Vec<&Proc> = procs.iter().filter(|p| p.uid == me.uid).collect();
    let mut kill: Vec<i32> = mine.iter().filter(|p| Some(p.pgid) == group).map(|p| p.pid).collect();
    let servers: Vec<(&Proc, Server, &str)> = mine.iter().filter_map(|p| served(p).map(|(kind, point)| (*p, kind, point))).filter(|(_, _, point)| ours(point, &me.home)).collect();
    for (proc, _, _) in &servers {
        if proc.ppid == 1 && proc.age >= ORPHAN_AGE && !kill.contains(&proc.pid) {
            kill.push(proc.pid);
        }
    }
    let ending: HashSet<i32> = kill.iter().copied().collect();
    for (proc, kind, _) in &servers {
        if *kind == Server::Nfs && ending.contains(&proc.ppid) && !kill.contains(&proc.pid) {
            kill.push(proc.pid);
        }
    }
    let alive: HashSet<&str> = servers.iter().filter(|(p, _, _)| !kill.contains(&p.pid)).map(|(_, _, point)| *point).collect();
    let mut unmount: Vec<String> = Vec::new();
    for m in mounts {
        if owned(m, me) && ours(&m.point, &me.home) && !alive.contains(m.point.as_str()) && !unmount.contains(&m.point) {
            unmount.push(m.point.clone());
        }
    }
    Plan { kill, unmount }
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && !text.trim().is_empty()).then_some(text)
}

fn surveyed(ps: Option<String>, mount: Option<String>, pid: i32) -> Option<(Vec<Proc>, Vec<Mounted>)> {
    let procs = parse_ps(&ps?);
    let mounts = parse_mounts(&mount?);
    procs.iter().any(|p| p.pid == pid).then_some((procs, mounts))
}

fn due(plan: &Plan, point: &str, now: Option<&(Vec<Proc>, Vec<Mounted>)>, me: &Me) -> bool {
    let Some((procs, mounts)) = now else { return false };
    let mounted = mounts.iter().any(|m| m.point == point && owned(m, me));
    let held = procs.iter().any(|p| !plan.kill.contains(&p.pid) && served(p).is_some_and(|(_, at)| at == point));
    mounted && !held
}

pub fn me() -> Me {
    let uid = nix::unistd::getuid();
    let user = nix::unistd::User::from_uid(uid).ok().flatten();
    Me {
        uid: uid.as_raw(),
        name: user.as_ref().map(|u| u.name.clone()).unwrap_or_default(),
        home: user.map(|u| u.dir.to_string_lossy().into_owned()).unwrap_or_else(|| crate::config::home().to_string_lossy().into_owned()),
    }
}

pub fn survey() -> Option<(Vec<Proc>, Vec<Mounted>)> {
    let mount = output("mount", &[]);
    surveyed(output("ps", PS), mount, std::process::id() as i32)
}

fn alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

fn signal_all(pids: &[i32], signal: nix::sys::signal::Signal) {
    for pid in pids {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(*pid), signal);
    }
}

fn finished_within(child: &mut std::process::Child, limit: Duration) -> Option<bool> {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status.success());
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

fn force_unmount(point: &str) {
    let tries: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("umount", &["-f"]), ("diskutil", &["unmount", "force"])]
    } else {
        &[("fusermount3", &["-u", "-z"]), ("fusermount", &["-u", "-z"]), ("umount", &["-l"])]
    };
    for (program, args) in tries {
        let Ok(mut child) = Command::new(program).args(*args).arg(point).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { continue };
        match finished_within(&mut child, UNMOUNT_TIMEOUT) {
            Some(true) => return,
            Some(false) => {}
            None => {
                std::thread::spawn(move || child.wait());
            }
        }
    }
}

pub fn carry_out(plan: &Plan) {
    signal_all(&plan.kill, nix::sys::signal::Signal::SIGTERM);
    let deadline = Instant::now() + TERM_GRACE;
    while plan.kill.iter().any(|p| alive(*p)) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    signal_all(&plan.kill.iter().copied().filter(|p| alive(*p)).collect::<Vec<_>>(), nix::sys::signal::Signal::SIGKILL);
    if plan.unmount.is_empty() {
        return;
    }
    let me = me();
    for point in &plan.unmount {
        if due(plan, point, survey().as_ref(), &me) {
            force_unmount(point);
        }
    }
}

pub fn remove_run_files(run: &str) {
    use std::os::unix::fs::MetadataExt;
    let Some(mounts) = output("mount", &[]).map(|text| parse_mounts(&text)) else { return };
    let Ok(tmp) = std::fs::metadata("/tmp") else { return };
    let Ok(entries) = std::fs::read_dir("/tmp") else { return };
    let mounted: HashSet<String> = mounts.into_iter().filter_map(|m| m.point.rsplit('/').next().map(str::to_owned)).collect();
    let (dotted, dashed) = (format!("claudette-{run}."), format!("claudette-{run}-"));
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(&dotted) || name.starts_with(&dashed)) || mounted.contains(&name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_file(path);
        } else if std::fs::metadata(&path).is_ok_and(|m| m.dev() == tmp.dev()) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub fn sweep(group: Option<i32>) {
    if let Some((procs, mounts)) = survey() {
        carry_out(&plan(&procs, &mounts, &me(), group));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/alice";

    fn me() -> Me {
        Me { uid: 501, name: "alice".into(), home: HOME.into() }
    }

    fn ps(lines: &[&str]) -> Vec<Proc> {
        parse_ps(&lines.join("\n"))
    }

    const MOUNTS: &str = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
fuse-t:/claudette on /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3 (nfs, nodev, nosuid, mounted by alice)
fuse-t:/claudette on /private/tmp/claudette-ec549438008d33a6.plugins (nfs, nodev, nosuid, mounted by alice)
fuse-t:/claudette on /private/tmp/claudette-ec549438008d33a6.sessions (nfs, nodev, nosuid, mounted by alice)
fuse-t:/claudette on /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1 (nfs, nodev, nosuid, mounted by alice)
fuse-t:/client on /Users/alice/work/client (nfs, nodev, nosuid, mounted by alice)
fuse-t:/claudette-config on /private/tmp/claudette-0123456789abcdef.plugins (nfs, nodev, nosuid, mounted by someone)";

    #[test]
    fn ps_and_mount_output_parse_as_the_remote_machine_prints_them() {
        let procs = ps(&[
            "  82832 82794 82794   501    01:08:47 /usr/local/bin/sshfs -f -o slave,uid=501,gid=20,cache=no,noappledouble,volname=claudette :/ /Users/alice/.claudette/ws/5c0ffee12345/hub-a74cb434",
            "  82871 82832 82871   501 2-01:08:47 /usr/local/bin/go-nfsv4 --volname claudette /Users/alice/.claudette/ws/5c0ffee12345/hub-a74cb434",
            "    7    1     7     0       00:05 /sbin/launchd",
        ]);
        assert_eq!(procs.len(), 3);
        assert_eq!((procs[0].pid, procs[0].ppid, procs[0].pgid, procs[0].uid), (82832, 82794, 82794, 501));
        assert_eq!(procs[0].age, Duration::from_secs(3600 + 8 * 60 + 47));
        assert_eq!(procs[1].age, Duration::from_secs(2 * 86400 + 3600 + 8 * 60 + 47));
        assert_eq!(procs[2].age, Duration::from_secs(5));
        assert_eq!(served(&procs[0]), Some((Server::Sshfs, "/Users/alice/.claudette/ws/5c0ffee12345/hub-a74cb434")));
        assert_eq!(served(&procs[1]), Some((Server::Nfs, "/Users/alice/.claudette/ws/5c0ffee12345/hub-a74cb434")));
        let mounts = parse_mounts(MOUNTS);
        assert_eq!(mounts.len(), 6);
        assert_eq!(mounts[1], Mounted { point: "/private/tmp/claudette-ec549438008d33a6.plugins".into(), owner: "alice".into() });
        let linux = parse_mounts(":/ on /tmp/claudette-0123456789abcdef.plugins type fuse.sshfs (rw,nosuid,nodev,relatime,user_id=1000,group_id=1000)");
        assert_eq!(linux, [Mounted { point: "/tmp/claudette-0123456789abcdef.plugins".into(), owner: "1000".into() }]);
    }

    #[test]
    fn macfuse_rows_parse_so_a_dead_runs_mounts_are_unmounted_before_its_files_go() {
        let plugins = "/private/tmp/claudette-ec549438008d33a6.plugins";
        let api = "/Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3";
        let mounts = parse_mounts(&format!(
            "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
:/ on {plugins} (macfuse, nodev, nosuid, read-only, synchronous, mounted by alice)
:/ on {api} (macfuse, nodev, nosuid, synchronous, mounted by alice)
drive: on /Users/alice/Drive (macfuse, nodev, nosuid, synchronous, mounted by alice)
:/ on /private/tmp/claudette-0123456789abcdef.plugins (macfuse, nodev, nosuid, read-only, synchronous, mounted by bob)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)"
        ));
        assert_eq!(
            mounts,
            [
                Mounted { point: plugins.into(), owner: "alice".into() },
                Mounted { point: api.into(), owner: "alice".into() },
                Mounted { point: "/Users/alice/Drive".into(), owner: "alice".into() },
                Mounted { point: "/private/tmp/claudette-0123456789abcdef.plugins".into(), owner: "bob".into() },
            ]
        );
        assert_eq!(plan(&[], &mounts, &me(), None).unmount, [plugins, api]);
    }

    #[test]
    fn orphans_of_claudette_go_and_so_do_their_dead_mounts_while_live_sessions_and_the_users_own_sshfs_stay() {
        let procs = ps(&[
            "  100     1   100   501    10:00 /usr/local/bin/sshfs -f -o slave,uid=501,gid=20,volname=claudette :/ /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3",
            "  101   100   101   501    10:00 /usr/local/bin/go-nfsv4 --volname claudette /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3",
            "  110     1   110   501    09:59 /usr/local/bin/go-nfsv4 --volname claudette-config /private/tmp/claudette-ec549438008d33a6.plugins",
            "  200   190   190   501    30:00 /usr/local/bin/sshfs -f -o slave,uid=501,gid=20,volname=claudette :/ /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1",
            "  201   200   201   501    30:00 /usr/local/bin/go-nfsv4 --volname claudette /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1",
            "  300     1   300   501  1-00:00:00 /usr/local/bin/sshfs -f -o reconnect,uid=501 me@laptop:/work /Users/alice/work/client",
            "  301   300   301   501  1-00:00:00 /usr/local/bin/go-nfsv4 --volname client /Users/alice/work/client",
            "  310     1   310   501  1-00:00:00 /usr/local/bin/sshfs -f -o slave :/ /Users/alice/mnt/other",
            "  400     1   400   502    10:00 /usr/local/bin/sshfs -f -o slave :/ /private/tmp/claudette-0123456789abcdef.plugins",
        ]);
        let plan = plan(&procs, &parse_mounts(MOUNTS), &me(), None);
        assert_eq!(plan.kill, [100, 110, 101]);
        assert_eq!(
            plan.unmount,
            ["/Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3", "/private/tmp/claudette-ec549438008d33a6.plugins", "/private/tmp/claudette-ec549438008d33a6.sessions"]
        );
    }

    #[test]
    fn an_orphan_is_left_until_it_is_old_enough_and_taken_at_that_age() {
        let line = |age: &str| format!("  100     1   100   501    {age} /usr/local/bin/go-nfsv4 --volname claudette-config /private/tmp/claudette-ec549438008d33a6.plugins");
        let mounts = parse_mounts(MOUNTS);
        assert!(plan(&ps(&[&line("00:59")]), &mounts, &me(), None).kill.is_empty());
        assert_eq!(plan(&ps(&[&line("01:00")]), &mounts, &me(), None).kill, [100]);
    }

    #[test]
    fn a_session_that_ended_takes_everything_left_in_its_group_at_any_age_and_the_servers_it_started() {
        let procs = ps(&[
            "  200     1   190   501    00:03 /usr/local/bin/sshfs -f -o slave,uid=501 :/ /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1",
            "  201   200   201   501    00:03 /usr/local/bin/go-nfsv4 --volname claudette /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1",
            "  202     1   190   501    00:03 /Users/alice/.claudette/bin/f6c5/claudette __helper sftp /tmp/claudette-ec549438008d33a6-1.sock /private/tmp/x.warm",
            "  500   490   490   501    00:03 /usr/local/bin/sshfs -f -o slave,uid=501 :/ /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3",
        ]);
        let plan = plan(&procs, &[], &me(), Some(190));
        assert_eq!(plan.kill, [200, 202, 201]);
    }

    #[test]
    fn a_process_query_that_failed_or_listed_something_else_stops_the_sweep() {
        let listing = "  100     1   100   501    10:00 /usr/local/bin/sshfs -f -o slave :/ /private/tmp/claudette-ec549438008d33a6.plugins\n   42     1    42   501    00:01 claudette __helper hold";
        let mount = Some(MOUNTS.to_owned());
        assert!(surveyed(Some(listing.into()), mount.clone(), 42).is_some());
        let failed = [
            output("claudette-no-such-program", &[]),
            output("sh", &["-c", &format!("printf '%s\\n' '{listing}'; exit 1")]),
            output("true", &[]),
            Some("  PID TTY          TIME CMD\n   42 ?        00:00:01 claudette".into()),
            Some(listing.lines().next().unwrap().into()),
        ];
        for ps in failed {
            assert_eq!(surveyed(ps, mount.clone(), 42), None);
        }
        assert_eq!(surveyed(Some(listing.into()), output("false", &[]), 42), None);
    }

    #[test]
    fn a_planned_unmount_is_left_when_a_live_server_holds_the_point_again_or_it_is_gone_or_unknown() {
        let mounts = parse_mounts(MOUNTS);
        let api = "/Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3";
        let web = "/Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1";
        let plugins = "/private/tmp/claudette-ec549438008d33a6.plugins";
        let snapshot = ps(&["  100     1   100   501    10:00 /usr/local/bin/sshfs -f -o slave,uid=501 :/ /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3"]);
        let plan = plan(&snapshot, &mounts, &me(), None);
        assert_eq!(plan.kill, [100]);
        assert!([api, web, plugins].iter().all(|p| plan.unmount.iter().any(|u| u == p)));
        let now = ps(&[
            "  100     1   100   501    10:02 /usr/local/bin/sshfs -f -o slave,uid=501 :/ /Users/alice/.claudette/ws/5c0ffee12345/api-7a2b55c3",
            "  900   890   890   501    00:01 /usr/local/bin/sshfs -f -o slave,uid=501 :/ /Users/alice/.claudette/ws/5c0ffee12345/web-2d341ca1",
        ]);
        let gone: Vec<Mounted> = mounts.iter().filter(|m| m.point != plugins).cloned().collect();
        let fresh = (now, gone);
        assert!(due(&plan, api, Some(&fresh), &me()));
        assert!(!due(&plan, web, Some(&fresh), &me()));
        assert!(!due(&plan, plugins, Some(&fresh), &me()));
        assert!(!due(&plan, api, None, &me()));
    }

    #[test]
    fn the_sweep_of_an_ended_session_stops_its_sshfs_and_the_server_that_left_its_group() {
        use std::os::unix::process::CommandExt;
        let point = format!("{}/{}/test-{}/p", super::me().home, crate::mount::workdir::ROOT, std::process::id());
        let server = format!("perl -e 'use POSIX; POSIX::setsid(); exec {{\"/bin/sh\"}} \"go-nfsv4\", \"-c\", \"sleep 30; :\", \"--volname\", \"claudette\", $ARGV[0]' '{point}' & sleep 30; :");
        let mut sshfs = Command::new("/bin/sh").arg0("sshfs").args(["-c", &server, "-f", "-o", "slave,uid=1", ":/", &point]).process_group(0).spawn().unwrap();
        let group = sshfs.id() as i32;
        let find = || survey().into_iter().flat_map(|(procs, _)| procs).find(|p| served(p) == Some((Server::Nfs, point.as_str())) && p.pgid == p.pid);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = find();
        while found.is_none() && Instant::now() < deadline {
            std::thread::sleep(POLL);
            found = find();
        }
        let nfs = found.expect("the server started");
        assert_eq!((nfs.ppid, nfs.pgid), (group, nfs.pid));
        sweep(Some(group));
        assert!(sshfs.try_wait().unwrap().is_some());
        let deadline = Instant::now() + Duration::from_secs(3);
        while alive(nfs.pid) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        assert!(!alive(nfs.pid));
    }
}

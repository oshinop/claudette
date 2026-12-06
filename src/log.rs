use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<Option<String>> = OnceLock::new();

pub fn open(path: Option<String>) {
    let _ = LOG_FILE.set(path);
}

pub fn enabled() -> bool {
    matches!(LOG_FILE.get(), Some(Some(_)))
}

pub fn trace(dir: &str, line: &str) {
    if let Some(Some(path)) = LOG_FILE.get() {
        append(path, dir, line);
    }
}

fn append(path: &str, dir: &str, line: &str) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let entry = serde_json::json!({ "t": t as u64, "pid": std::process::id(), "dir": dir, "line": line });
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{entry}\n").as_bytes());
    }
}

static HELD: Mutex<Option<Vec<String>>> = Mutex::new(None);

pub fn warn(message: &str) {
    trace("warn", message);
    stderr_line(&format!("claudette: {message}"));
}

pub fn stderr_line(line: &str) {
    match HELD.lock().unwrap().as_mut() {
        Some(held) => held.push(line.to_owned()),
        None => write_stderr(line),
    }
}

fn write_stderr(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

pub fn hold_warnings() -> HeldWarnings {
    HELD.lock().unwrap().get_or_insert_with(Vec::new);
    HeldWarnings
}

pub struct HeldWarnings;

impl Drop for HeldWarnings {
    fn drop(&mut self) {
        for line in HELD.lock().unwrap().take().unwrap_or_default() {
            write_stderr(&line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_written_at_the_same_time_stay_whole() {
        let path = std::env::temp_dir().join(format!("ct-log-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let path = path.to_string_lossy().into_owned();
        let writers: Vec<_> = (b'a'..=b'h')
            .map(|letter| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let line = String::from_utf8(vec![letter; 2048]).unwrap();
                    for _ in 0..200 {
                        append(&path, "hook", &line);
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let whole = written.lines().filter(|entry| {
            let entry: Option<serde_json::Value> = serde_json::from_str(entry).ok();
            let line = entry.as_ref().and_then(|entry| entry["line"].as_str());
            line.is_some_and(|line| line.len() == 2048 && line.bytes().all(|b| b == line.as_bytes()[0]))
        });
        assert_eq!((whole.count(), written.lines().count()), (1600, 1600));
    }
}

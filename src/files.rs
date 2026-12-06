use std::fs::OpenOptions;
use std::io::{Error, ErrorKind, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const PRIVATE: u32 = 0o600;
pub const SHARED: u32 = 0o666;

const LOCK_STALE: Duration = Duration::from_secs(10);
const LOCK_WAIT: Duration = Duration::from_secs(15);
const LOCK_POLL: Duration = Duration::from_millis(50);

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub fn replace(path: &Path, bytes: &[u8], mode_when_new: u32) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let dir = target.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.claudette.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(mode_when_new).open(&tmp)?;
    let done = file
        .write_all(bytes)
        .and_then(|()| match std::fs::metadata(&target) {
            Ok(existing) => file.set_permissions(existing.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp, &target));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

pub struct Lock(PathBuf);

impl Lock {
    pub fn take(file: &Path) -> Result<Lock> {
        Lock::take_within(file, LOCK_WAIT)
    }

    fn take_within(file: &Path, wait: Duration) -> Result<Lock> {
        let dir = beside(file, ".lock");
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let deadline = Instant::now() + wait;
        loop {
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Lock(dir)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let abandoned = std::fs::metadata(&dir).and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LOCK_STALE));
                    if abandoned {
                        let _ = std::fs::remove_dir(&dir);
                    } else if Instant::now() >= deadline {
                        return Err(Error::new(ErrorKind::WouldBlock, format!("{} is locked by another process", file.display())));
                    } else {
                        std::thread::sleep(LOCK_POLL);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ct-files-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn a_reader_never_sees_a_file_half_replaced() {
        let dir = dir("replace");
        let path = dir.join("settings.json");
        let (old, new) = (vec![b'a'; 1 << 20], vec![b'b'; 1 << 20]);
        replace(&path, &old, SHARED).unwrap();
        let reader = {
            let (path, old, new) = (path.clone(), old.clone(), new.clone());
            std::thread::spawn(move || (0..200).all(|_| std::fs::read(&path).is_ok_and(|seen| seen == old || seen == new)))
        };
        for _ in 0..20 {
            replace(&path, &new, SHARED).unwrap();
            replace(&path, &old, SHARED).unwrap();
        }
        assert!(reader.join().unwrap());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replaced_file_keeps_its_mode_and_stays_behind_its_link() {
        let dir = dir("mode");
        std::fs::create_dir_all(dir.join("real")).unwrap();
        let (real, link) = (dir.join("real/claude.json"), dir.join(".claude.json"));
        replace(&real, b"{}", PRIVATE).unwrap();
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        replace(&link, b"{\"a\":1}", PRIVATE).unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&real).unwrap(), b"{\"a\":1}");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lock_is_held_until_dropped_and_an_abandoned_one_is_taken_over() {
        let dir = dir("lock");
        let file = dir.join(".claude.json");
        let held = Lock::take(&file).unwrap();
        assert!(dir.join(".claude.json.lock").is_dir());
        assert_eq!(Lock::take_within(&file, Duration::ZERO).err().map(|e| e.kind()), Some(ErrorKind::WouldBlock));
        drop(held);
        assert!(!dir.join(".claude.json.lock").exists());

        std::fs::create_dir(dir.join(".claude.json.lock")).unwrap();
        let fresh = std::time::SystemTime::now() - LOCK_STALE + Duration::from_secs(2);
        std::fs::File::open(dir.join(".claude.json.lock")).unwrap().set_modified(fresh).unwrap();
        assert!(Lock::take_within(&file, Duration::ZERO).is_err());
        let stale = std::time::SystemTime::now() - LOCK_STALE - Duration::from_secs(2);
        std::fs::File::open(dir.join(".claude.json.lock")).unwrap().set_modified(stale).unwrap();
        drop(Lock::take_within(&file, Duration::ZERO).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

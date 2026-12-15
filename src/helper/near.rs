use std::collections::{HashMap, VecDeque};
use std::io::{IsTerminal, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use russh_sftp::protocol::{Attrs, Close, Data, Extended, File, FileAttributes, Fstat, Handle, Init, Name, OpenFlags, Packet, Read, StatusCode, Version};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::mount::sftp::{DIGEST, LineWriter, OPEN_AS, OpenAs, next_batch};
use crate::mount::warm::{self, Warm};
use crate::mount::workdir::PathMap;

const TTL: Duration = Duration::from_secs(10);
const DRAIN: Duration = Duration::from_secs(10);
const FETCH_CHUNK: u32 = 256 << 10;
const FETCH_WINDOW: u64 = 4;
const FETCH_MAX: u64 = 8 << 20;
const WHOLE_MAX: u64 = 64 << 20;
const KEPT_TAIL: u64 = 1 << 20;
const PAGE: u64 = 4 << 10;
const WHOLE_READ: u64 = u128::BITS as u64 * PAGE;
const QUEUE_MAX: usize = 16 << 20;
const MAX_PACKET: u32 = 4 << 20;

const SSH_FXP_VERSION: u8 = 2;

fn norm(path: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

fn split(path: &str) -> Option<(&str, &str)> {
    if path == "/" {
        return None;
    }
    let at = path.rfind('/')?;
    Some((if at == 0 { "/" } else { &path[..at] }, &path[at + 1..]))
}

fn is_transcript(path: &str) -> bool {
    path.ends_with(".jsonl")
}

fn part(data: &[u8], at: u64, len: u32) -> Option<&[u8]> {
    let start = usize::try_from(at).unwrap_or(usize::MAX).min(data.len());
    let end = start.saturating_add(len as usize).min(data.len());
    (start < end || len == 0).then(|| &data[start..end])
}

fn unix_now() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0)
}

fn with_id(raw: &Bytes, id: u32) -> Bytes {
    let mut out = BytesMut::with_capacity(raw.len() + 4);
    out.put_u32(raw.len() as u32);
    out.put_u8(raw[0]);
    out.put_u32(id);
    out.put_slice(&raw[5..]);
    out.freeze()
}

fn is_ok(packet: &Option<Packet>) -> bool {
    matches!(packet, Some(Packet::Status(s)) if s.status_code == StatusCode::Ok)
}

fn status_of(packet: &Option<Packet>) -> StatusCode {
    match packet {
        Some(Packet::Status(s)) => s.status_code,
        _ => StatusCode::Failure,
    }
}

struct Fresh<T> {
    value: T,
    at: Instant,
}

impl<T> Fresh<T> {
    fn new(value: T) -> Fresh<T> {
        Fresh { value, at: Instant::now() }
    }

    fn get(&self) -> Option<&T> {
        (self.at.elapsed() < TTL).then_some(&self.value)
    }
}

#[derive(Default)]
struct Cache {
    attrs: HashMap<String, Fresh<Option<FileAttributes>>>,
    listings: HashMap<String, Fresh<Vec<File>>>,
    contents: HashMap<String, Fresh<Bytes>>,
}

impl Cache {
    fn load(warm: Warm, writeback: bool) -> (Self, HashMap<String, Kept>) {
        let mut cache = Cache::default();
        for (path, attrs) in warm.attrs {
            cache.attrs.insert(path, Fresh::new(attrs));
        }
        for (path, files) in warm.listings {
            cache.listings.insert(path, Fresh::new(files));
        }
        let mut kept = HashMap::new();
        for (path, data) in warm.contents {
            match cache.lookup(&path) {
                Some(Some(attrs)) if writeback && is_transcript(&path) => {
                    kept.insert(path, Kept { base: 0, data, attrs, refused: false });
                }
                _ => {
                    cache.contents.insert(path, Fresh::new(Bytes::from(data)));
                }
            }
        }
        (cache, kept)
    }

    fn lookup(&self, path: &str) -> Option<Option<FileAttributes>> {
        if let Some(attrs) = self.attrs.get(path).and_then(Fresh::get) {
            return Some(attrs.clone());
        }
        let (dir, name) = split(path)?;
        let files = self.listing(dir)?;
        Some(files.iter().find(|f| f.filename == name).map(|f| f.attrs.clone()))
    }

    fn listing(&self, path: &str) -> Option<&Vec<File>> {
        self.listings.get(path).and_then(Fresh::get)
    }

    fn content(&self, path: &str) -> Option<Bytes> {
        self.contents.get(path).and_then(Fresh::get).cloned()
    }

    fn is_dir(&self, path: &str) -> bool {
        self.listing(path).is_some() || self.lookup(path).flatten().is_some_and(|a| a.is_dir())
    }

    fn forget(&mut self, path: &str) {
        self.attrs.remove(path);
        self.contents.remove(path);
        self.listings.remove(path);
        if let Some((dir, _)) = split(path) {
            self.attrs.remove(dir);
            self.listings.remove(dir);
        }
    }

    fn forget_below(&mut self, path: &str) {
        self.forget(path);
        let prefix = format!("{}/", path.trim_end_matches('/'));
        self.attrs.retain(|p, _| !p.starts_with(&prefix));
        self.listings.retain(|p, _| !p.starts_with(&prefix));
        self.contents.retain(|p, _| !p.starts_with(&prefix));
    }
}

struct Kept {
    base: u64,
    data: Vec<u8>,
    attrs: FileAttributes,
    refused: bool,
}

impl Kept {
    fn new(mode: u32) -> Kept {
        let now = unix_now();
        let attrs = FileAttributes { permissions: Some(0o100000 | (mode & 0o777)), atime: Some(now), mtime: Some(now), ..FileAttributes::default() };
        Kept { base: 0, data: vec![], attrs, refused: false }
    }

    fn len(&self) -> u64 {
        self.base + self.data.len() as u64
    }

    fn attrs(&self) -> FileAttributes {
        let mut attrs = self.attrs.clone();
        attrs.size = Some(self.len());
        attrs
    }

    fn touch(&mut self) {
        self.attrs.mtime = Some(unix_now());
    }

    fn resize(&mut self, size: u64) {
        self.base = self.base.min(size);
        self.data.resize(usize::try_from(size - self.base).unwrap_or(usize::MAX), 0);
    }

    fn edit<T>(&mut self, change: impl FnOnce(&mut Tail) -> T) -> T {
        let mut tail = Tail { base: self.base, at: 0, data: std::mem::take(&mut self.data) };
        let changed = change(&mut tail);
        self.data = tail.data;
        changed
    }
}

struct Tail {
    base: u64,
    at: u64,
    data: Vec<u8>,
}

impl Write for Tail {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let end = self.at + bytes.len() as u64;
        let skipped = self.base.saturating_sub(self.at).min(bytes.len() as u64) as usize;
        if skipped < bytes.len() {
            let start = (self.at.max(self.base) - self.base) as usize;
            let stop = (end - self.base) as usize;
            if self.data.len() < stop {
                self.data.resize(stop, 0);
            }
            self.data[start..stop].copy_from_slice(&bytes[skipped..]);
        }
        self.at = end;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for Tail {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => (self.base + self.data.len() as u64).checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

enum Local {
    Dir(Vec<File>),
    Snapshot { data: Bytes, attrs: FileAttributes },
    Kept { path: String, lines: Option<LineWriter>, failed: Option<StatusCode>, through: bool },
}

struct Remote {
    path: String,
    writes: bool,
    head: Option<u128>,
    current: bool,
}

impl Remote {
    fn reads_head(&mut self, offset: u64, len: u32) -> bool {
        let Some(head) = self.head.as_mut() else { return false };
        for page in offset / PAGE..(offset + u64::from(len)).div_ceil(PAGE).min(WHOLE_READ / PAGE) {
            *head |= 1 << page;
        }
        if *head != u128::MAX {
            return false;
        }
        self.head = None;
        true
    }
}

struct Whole {
    path: String,
    data: Bytes,
    attrs: FileAttributes,
}

enum KeptChange {
    None,
    Remove(String),
    Rename(String, String),
}

enum Then {
    Refresh(Bytes),
    Pass,
    Lstat(String),
    OpenDir(String),
    ReadDir(String),
    Open { path: String, writes: bool },
    Close(String),
    Changed { forget: Vec<String>, below: bool, kept: KeptChange },
    MadeDir(String),
    Behind(String),
    Opened { handle: String, path: String, writes: bool },
    FetchOpen(String),
    FetchRead(String, u64),
    FetchStat(String),
    FetchDigest(String),
    Touched(String),
}

struct Pending {
    client: Option<u32>,
    then: Then,
    epoch: u64,
}

struct Fetch {
    path: String,
    handle: String,
    attrs: FileAttributes,
    base: u64,
    data: Vec<u8>,
    next: u64,
    waiting: usize,
    done: bool,
    wanted: Wanted,
    held: VecDeque<Bytes>,
}

enum Wanted {
    Open { id: u32, pflags: OpenFlags, attrs: FileAttributes, raw: Bytes, seed: Option<Bytes> },
    Read { lasting: bool },
}

impl Fetch {
    fn limit(&self) -> u64 {
        match self.wanted {
            Wanted::Open { .. } => FETCH_MAX,
            Wanted::Read { .. } => WHOLE_MAX,
        }
    }

    fn holds(&self, packet: Option<&Packet>) -> bool {
        match (&self.wanted, packet) {
            (Wanted::Open { .. }, _) => true,
            (Wanted::Read { .. }, Some(Packet::Read(Read { handle, .. }) | Packet::Fstat(Fstat { handle, .. }))) => *handle == self.handle,
            (Wanted::Read { .. }, _) => false,
        }
    }
}

enum Act {
    Behind(String),
    Answer(StatusCode),
    Through(Option<String>),
}

#[derive(Default)]
struct Queue {
    bytes: AtomicUsize,
    drained: Notify,
}

struct Near {
    refresh_due: Option<Instant>,
    refreshing: bool,
    writeback: Option<PathMap>,
    cache: Cache,
    kept: HashMap<String, Kept>,
    local: HashMap<String, Local>,
    remote_dirs: HashMap<String, (String, Vec<File>, u64)>,
    remote_files: HashMap<String, Remote>,
    pending: HashMap<u32, Pending>,
    next_id: u32,
    next_handle: u64,
    epoch: u64,
    version: Option<(u32, HashMap<String, String>)>,
    client_waits: bool,
    fetch: Option<Fetch>,
    whole: Option<Fresh<Whole>>,
    warning: Option<String>,
    to_client: mpsc::UnboundedSender<Bytes>,
    to_server: mpsc::UnboundedSender<Bytes>,
    queue: Arc<Queue>,
}

impl Near {
    fn new(mut warm: Warm, writeback: bool, to_client: mpsc::UnboundedSender<Bytes>, to_server: mpsc::UnboundedSender<Bytes>, queue: Arc<Queue>) -> Near {
        let writeback = if writeback { warm.paths.as_ref().map(PathMap::from_parts) } else { None };
        let version = warm.version.take();
        let (cache, kept) = Cache::load(warm, writeback.is_some());
        let near = Near {
            writeback,
            cache,
            kept,
            local: HashMap::new(),
            remote_dirs: HashMap::new(),
            remote_files: HashMap::new(),
            pending: HashMap::new(),
            next_id: 0,
            next_handle: 0,
            epoch: 0,
            version,
            refresh_due: None,
            refreshing: false,
            client_waits: false,
            fetch: None,
            whole: None,
            warning: None,
            to_client,
            to_server,
            queue,
        };
        if let Ok(init) = Bytes::try_from(Packet::Init(Init { version: 3, extensions: HashMap::new() })) {
            near.send_server(init);
        }
        near
    }

    fn idle(&self) -> bool {
        self.pending.is_empty() && self.fetch.is_none()
    }

    fn client_left(&mut self) {
        self.fetch.take_if(|fetch| matches!(fetch.wanted, Wanted::Read { .. }));
    }

    fn congested(&self) -> bool {
        self.queue.bytes.load(Ordering::Relaxed) > QUEUE_MAX
    }

    fn send_server(&self, bytes: Bytes) {
        self.queue.bytes.fetch_add(bytes.len(), Ordering::Relaxed);
        let _ = self.to_server.send(bytes);
    }

    fn unsaved(&mut self, code: StatusCode) {
        if self.warning.is_none() {
            let warning = format!("claudette: the local machine could not save the session's transcript: {code}");
            if !std::io::stderr().is_terminal() {
                eprintln!("{warning}");
            }
            self.warning = Some(warning);
        }
    }

    fn behind(&self) -> bool {
        let mut held = self.fetch.iter().flat_map(|fetch| &fetch.held);
        self.pending.values().any(|p| matches!(p.then, Then::Behind(_)))
            || held.any(|raw| matches!(Packet::try_from(&mut raw.clone()), Ok(Packet::Write(_) | Packet::FSetStat(_) | Packet::SetStat(_) | Packet::Remove(_) | Packet::Rename(_))))
    }

    fn fail(&mut self, path: &str, code: StatusCode) {
        for local in self.local.values_mut() {
            if let Local::Kept { path: kept, failed, .. } = local
                && kept == path
            {
                failed.get_or_insert(code);
            }
        }
        self.kept.remove(path);
        self.forget(path);
        self.unsaved(code);
    }

    fn reply(&self, packet: Packet) {
        if let Ok(bytes) = Bytes::try_from(packet) {
            let _ = self.to_client.send(bytes);
        }
    }

    fn status(&self, id: u32, code: StatusCode) {
        self.reply(Packet::error(id, code));
    }

    fn take_id(&mut self, client: Option<u32>, then: Then) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        self.pending.insert(self.next_id, Pending { client, then, epoch: self.epoch });
        self.next_id
    }

    fn forward(&mut self, client: Option<u32>, raw: &Bytes, then: Then) {
        let id = self.take_id(client, then);
        self.send_server(with_id(raw, id));
    }

    fn send_own(&mut self, then: Then, packet: impl FnOnce(u32) -> Packet) {
        let id = self.take_id(None, then);
        if let Ok(bytes) = Bytes::try_from(packet(id)) {
            self.send_server(bytes);
        }
    }

    fn new_handle(&mut self) -> String {
        self.next_handle += 1;
        format!("n{}", self.next_handle)
    }

    fn forget(&mut self, path: &str) {
        self.epoch += 1;
        self.cache.forget(path);
        self.drop_whole(|whole| whole == path);
    }

    fn drop_whole(&mut self, gone: impl Fn(&str) -> bool) {
        self.whole.take_if(|whole| gone(&whole.value.path));
        if let Some(Fetch { path, wanted: Wanted::Read { lasting }, .. }) = self.fetch.as_mut()
            && gone(path)
        {
            *lasting = false;
        }
        for remote in self.remote_files.values_mut().filter(|remote| gone(&remote.path)) {
            remote.current = false;
        }
    }

    fn from_client(&mut self, raw: Bytes) {
        let packet = Packet::try_from(&mut raw.clone()).ok();
        if let Some(fetch) = self.fetch.as_mut().filter(|fetch| fetch.holds(packet.as_ref())) {
            fetch.held.push_back(raw);
            return;
        }
        let Some(packet) = packet else { return self.unknown(&raw) };
        if self.refresh_due.is_some_and(|when| Instant::now() >= when)
            && matches!(&packet, Packet::Lstat(_) | Packet::Stat(_) | Packet::OpenDir(_) | Packet::Open(_))
        {
            let data = self.cache.contents.iter().take(warm::MAX_DIGESTS).flat_map(|(path, entry)| warm::fingerprint(path, &entry.value)).collect();
            self.refreshing = true;
            self.send_own(Then::Refresh(raw), |id| Packet::Extended(Extended { id, request: warm::REFRESH.into(), data }));
            return;
        }
        match packet {
            Packet::Init(_) => self.init(),
            Packet::Lstat(r) => self.lstat(r.id, norm(&r.path), &raw),
            Packet::Stat(r) => self.stat(r.id, norm(&r.path), &raw),
            Packet::Fstat(r) => self.fstat(r.id, &r.handle, &raw),
            Packet::OpenDir(r) => self.opendir(r.id, norm(&r.path), &raw),
            Packet::ReadDir(r) => self.readdir(r.id, r.handle, &raw),
            Packet::Open(r) => self.open(r.id, norm(&r.filename), r.pflags, r.attrs, &raw),
            Packet::Read(r) => self.read(r.id, &r.handle, r.offset, r.len, &raw),
            Packet::Write(r) => self.write(r.id, r.handle, r.offset, &r.data, &raw),
            Packet::Close(r) => self.close(r.id, r.handle, &raw),
            Packet::FSetStat(r) => self.fsetstat(r.id, r.handle, &r.attrs, &raw),
            Packet::SetStat(r) => self.setstat(r.id, norm(&r.path), &r.attrs, &raw),
            Packet::Remove(r) => {
                let path = norm(&r.filename);
                self.change(r.id, &raw, vec![path.clone()], false, KeptChange::Remove(path));
            }
            Packet::Rename(r) => {
                let (from, to) = (norm(&r.oldpath), norm(&r.newpath));
                self.change(r.id, &raw, vec![from.clone(), to.clone()], true, KeptChange::Rename(from, to));
            }
            Packet::RmDir(r) => self.change(r.id, &raw, vec![norm(&r.path)], true, KeptChange::None),
            Packet::Symlink(r) => self.change(r.id, &raw, vec![norm(&r.linkpath)], false, KeptChange::None),
            Packet::MkDir(r) => {
                let path = norm(&r.path);
                self.forget(&path);
                self.forward(Some(r.id), &raw, Then::MadeDir(path));
            }
            Packet::RealPath(r) => self.forward(Some(r.id), &raw, Then::Pass),
            Packet::ReadLink(r) => self.forward(Some(r.id), &raw, Then::Pass),
            _ => self.unknown(&raw),
        }
    }

    fn unknown(&mut self, raw: &Bytes) {
        if raw.len() < 5 {
            return;
        }
        let id = u32::from_be_bytes(raw[1..5].try_into().expect("4 bytes"));
        self.epoch += 1;
        self.cache = Cache::default();
        self.drop_whole(|_| true);
        self.forward(Some(id), raw, Then::Pass);
    }

    fn init(&mut self) {
        match &self.version {
            Some((version, extensions)) => self.reply(Packet::Version(Version { version: *version, extensions: extensions.clone() })),
            None => self.client_waits = true,
        }
    }

    fn lstat(&mut self, id: u32, path: String, raw: &Bytes) {
        if let Some(kept) = self.kept.get(&path) {
            return self.reply(Packet::Attrs(Attrs { id, attrs: kept.attrs() }));
        }
        match self.cache.lookup(&path) {
            Some(Some(attrs)) => self.reply(Packet::Attrs(Attrs { id, attrs })),
            Some(None) => self.status(id, StatusCode::NoSuchFile),
            None => self.forward(Some(id), raw, Then::Lstat(path)),
        }
    }

    fn stat(&mut self, id: u32, path: String, raw: &Bytes) {
        if let Some(kept) = self.kept.get(&path) {
            return self.reply(Packet::Attrs(Attrs { id, attrs: kept.attrs() }));
        }
        match self.cache.lookup(&path) {
            Some(Some(attrs)) if !attrs.is_symlink() => self.reply(Packet::Attrs(Attrs { id, attrs })),
            Some(None) => self.status(id, StatusCode::NoSuchFile),
            _ => self.forward(Some(id), raw, Then::Pass),
        }
    }

    fn fstat(&mut self, id: u32, handle: &str, raw: &Bytes) {
        let attrs = match self.local.get(handle) {
            None => return self.forward(Some(id), raw, Then::Pass),
            Some(Local::Snapshot { attrs, .. }) => Some(attrs.clone()),
            Some(Local::Kept { path, .. }) => self.kept.get(path).map(Kept::attrs),
            Some(Local::Dir(_)) => None,
        };
        match attrs {
            Some(attrs) => self.reply(Packet::Attrs(Attrs { id, attrs })),
            None => self.status(id, StatusCode::Failure),
        }
    }

    fn opendir(&mut self, id: u32, path: String, raw: &Bytes) {
        if let Some(files) = self.cache.listing(&path) {
            let mut files = files.clone();
            for (kept_path, kept) in &self.kept {
                if let Some((dir, name)) = split(kept_path)
                    && dir == path
                {
                    match files.iter_mut().find(|f| f.filename == name) {
                        Some(file) => file.attrs = kept.attrs(),
                        None => files.push(File { filename: name.to_owned(), longname: String::new(), attrs: kept.attrs() }),
                    }
                }
            }
            let handle = self.new_handle();
            self.local.insert(handle.clone(), Local::Dir(files));
            return self.reply(Packet::Handle(Handle { id, handle }));
        }
        if matches!(self.cache.lookup(&path), Some(None)) {
            return self.status(id, StatusCode::NoSuchFile);
        }
        self.forward(Some(id), raw, Then::OpenDir(path));
    }

    fn readdir(&mut self, id: u32, handle: String, raw: &Bytes) {
        let batch = match self.local.get_mut(&handle) {
            None => return self.forward(Some(id), raw, Then::ReadDir(handle)),
            Some(Local::Dir(files)) => next_batch(files),
            Some(_) => return self.status(id, StatusCode::Failure),
        };
        match batch {
            Some(files) => self.reply(Packet::Name(Name { id, files })),
            None => self.status(id, StatusCode::Eof),
        }
    }

    fn open(&mut self, id: u32, path: String, pflags: OpenFlags, attrs: FileAttributes, raw: &Bytes) {
        let writes = pflags.intersects(OpenFlags::WRITE | OpenFlags::APPEND | OpenFlags::CREATE | OpenFlags::TRUNCATE);
        if self.kept.contains_key(&path) || (writes && self.writeback.is_some() && is_transcript(&path)) {
            return self.open_kept(id, path, pflags, attrs, raw);
        }
        if writes {
            return self.write_through(id, path, raw);
        }
        if let Some(whole) = self.whole.as_ref().and_then(Fresh::get).filter(|whole| whole.path == path) {
            let (data, attrs) = (whole.data.clone(), whole.attrs.clone());
            let handle = self.new_handle();
            self.local.insert(handle.clone(), Local::Snapshot { data, attrs });
            return self.reply(Packet::Handle(Handle { id, handle }));
        }
        match self.cache.lookup(&path) {
            Some(None) => return self.status(id, StatusCode::NoSuchFile),
            Some(Some(attrs)) => {
                if let Some(data) = self.cache.content(&path) {
                    let handle = self.new_handle();
                    self.local.insert(handle.clone(), Local::Snapshot { data, attrs });
                    return self.reply(Packet::Handle(Handle { id, handle }));
                }
            }
            None => {}
        }
        self.forward(Some(id), raw, Then::Open { path, writes: false });
    }

    fn write_through(&mut self, id: u32, path: String, raw: &Bytes) {
        self.forget(&path);
        self.forward(Some(id), raw, Then::Open { path, writes: true });
    }

    fn open_kept(&mut self, id: u32, path: String, pflags: OpenFlags, attrs: FileAttributes, raw: &Bytes) {
        let exclusive = pflags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE);
        if self.kept.contains_key(&path) {
            if exclusive {
                return self.status(id, StatusCode::Failure);
            }
            return self.open_kept_now(id, path, pflags, attrs);
        }
        let read = self.whole.as_ref().and_then(Fresh::get).filter(|whole| whole.path == path).map(|whole| Some(whole.attrs.clone()));
        match self.cache.lookup(&path).or(read) {
            Some(None) if !pflags.contains(OpenFlags::CREATE) => self.status(id, StatusCode::NoSuchFile),
            Some(None) if split(&path).is_some_and(|(dir, _)| self.cache.is_dir(dir)) => {
                self.kept.insert(path.clone(), Kept::new(attrs.permissions.unwrap_or(0o644)));
                self.open_kept_now(id, path, pflags, attrs);
            }
            Some(Some(existing)) if existing.is_regular() => {
                if exclusive {
                    self.status(id, StatusCode::Failure);
                } else if pflags.contains(OpenFlags::TRUNCATE) {
                    self.kept.insert(path.clone(), Kept { base: 0, data: vec![], attrs: existing, refused: false });
                    self.open_kept_now(id, path, pflags, attrs);
                } else {
                    let whole = self.whole.take_if(|whole| whole.value.path == path).filter(|whole| whole.get().is_some());
                    if whole.is_none() && !pflags.contains(OpenFlags::APPEND) && existing.len() > FETCH_MAX {
                        return self.write_through(id, path, raw);
                    }
                    let seed = whole.map(|whole| whole.value.data);
                    self.start_fetch(path, existing, Wanted::Open { id, pflags, attrs, raw: raw.clone(), seed });
                }
            }
            _ => self.write_through(id, path, raw),
        }
    }

    fn open_kept_now(&mut self, id: u32, path: String, pflags: OpenFlags, attrs: FileAttributes) {
        let writes = pflags.intersects(OpenFlags::WRITE | OpenFlags::APPEND | OpenFlags::CREATE | OpenFlags::TRUNCATE);
        let (size, partial) = {
            let kept = self.kept.get_mut(&path).expect("a kept transcript");
            if pflags.contains(OpenFlags::TRUNCATE) && kept.len() > 0 {
                kept.resize(0);
                kept.touch();
            }
            (kept.len(), kept.base > 0)
        };
        let handle = self.new_handle();
        let through = writes || partial;
        if through && let Ok(request) = russh_sftp::ser::to_bytes(&OpenAs { handle: handle.clone(), filename: path.clone(), pflags, attrs }) {
            self.send_own(Then::Opened { handle: handle.clone(), path: path.clone(), writes }, |id| Packet::Extended(Extended { id, request: OPEN_AS.into(), data: request.to_vec() }));
        }
        self.local.insert(handle.clone(), Local::Kept { path, lines: writes.then(|| LineWriter::new(pflags, size)), failed: None, through });
        self.reply(Packet::Handle(Handle { id, handle }));
    }

    fn start_fetch(&mut self, path: String, existing: FileAttributes, wanted: Wanted) {
        self.end_fetch(false);
        let handle = self.new_handle();
        let Ok(request) = russh_sftp::ser::to_bytes(&OpenAs { handle: handle.clone(), filename: path.clone(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }) else {
            if let Wanted::Open { id, raw, .. } = wanted {
                self.write_through(id, path, &raw);
            }
            return;
        };
        self.send_own(Then::FetchOpen(handle.clone()), |id| Packet::Extended(Extended { id, request: OPEN_AS.into(), data: request.to_vec() }));
        let asked = handle.clone();
        self.send_own(Then::FetchStat(handle.clone()), |id| Packet::Fstat(Fstat { id, handle: asked }));
        if matches!(wanted, Wanted::Open { seed: Some(_), .. }) {
            let asked = handle.clone();
            self.send_own(Then::FetchDigest(handle.clone()), |id| Packet::Extended(Extended { id, request: DIGEST.into(), data: asked.into_bytes() }));
        }
        self.fetch = Some(Fetch { path, handle, attrs: existing, base: 0, data: vec![], next: 0, waiting: 1, done: false, wanted, held: VecDeque::new() });
    }

    fn fetch_reader(&mut self, handle: String, path: String, lasting: bool, read: Bytes) {
        self.whole = None;
        let asked = handle.clone();
        self.send_own(Then::FetchStat(handle.clone()), |id| Packet::Fstat(Fstat { id, handle: asked }));
        self.fetch = Some(Fetch { path, handle, attrs: FileAttributes::empty(), base: 0, data: vec![], next: 0, waiting: 1, done: false, wanted: Wanted::Read { lasting }, held: VecDeque::from([read]) });
        self.fetch_more(FETCH_WINDOW);
    }

    fn fetch_more(&mut self, reads: u64) {
        for _ in 0..reads {
            let Some(fetch) = self.fetch.as_mut().filter(|f| f.next - f.base <= f.limit()) else { return };
            let (handle, offset) = (fetch.handle.clone(), fetch.next);
            fetch.next += u64::from(FETCH_CHUNK);
            fetch.waiting += 1;
            self.send_own(Then::FetchRead(handle.clone(), offset), |id| Packet::Read(Read { id, handle, offset, len: FETCH_CHUNK }));
        }
    }

    fn fetching(&self, handle: &str) -> bool {
        self.fetch.as_ref().is_some_and(|f| f.handle == handle)
    }

    fn fetched(&mut self, offset: u64, packet: Option<Packet>) {
        let Some(fetch) = self.fetch.as_mut() else { return };
        fetch.waiting -= 1;
        let at = fetch.base + fetch.data.len() as u64;
        match packet {
            Some(Packet::Data(chunk)) if offset == at => {
                fetch.data.extend_from_slice(&chunk.data);
                fetch.done |= chunk.data.len() < FETCH_CHUNK as usize;
            }
            Some(Packet::Status(s)) if s.status_code == StatusCode::Eof && offset >= at => fetch.done = true,
            _ => return self.end_fetch(false),
        }
        if !fetch.done {
            self.fetch_more(1);
        }
        if let Some(fetch) = self.fetch.as_ref()
            && fetch.waiting == 0
        {
            let done = fetch.done;
            self.end_fetch(done);
        }
    }

    fn fetch_stat(&mut self, packet: Option<Packet>) {
        let Some(fetch) = self.fetch.as_mut() else { return };
        fetch.waiting -= 1;
        let Some(Packet::Attrs(now)) = packet else { return self.end_fetch(false) };
        let size = now.attrs.len();
        fetch.attrs = now.attrs;
        let seeded = match &fetch.wanted {
            Wanted::Open { seed, .. } => Some(seed.is_some()),
            Wanted::Read { .. } => None,
        };
        match seeded {
            None if size > WHOLE_MAX => self.end_fetch(false),
            None => fetch.data.reserve(size as usize),
            Some(true) => {}
            Some(false) => self.fetch_open(),
        }
    }

    fn fetch_digest(&mut self, packet: Option<Packet>) {
        let Some(Fetch { wanted: Wanted::Open { seed, .. }, data, .. }) = self.fetch.as_mut() else { return };
        let Some(seed) = seed.take() else { return };
        if matches!(packet, Some(Packet::ExtendedReply(reply)) if reply.data == Sha256::digest(&seed)[..]) {
            *data = Vec::from(seed);
            self.end_fetch(true);
        } else {
            self.fetch_open();
        }
    }

    fn fetch_open(&mut self) {
        let Some(fetch) = self.fetch.as_mut() else { return };
        let size = fetch.attrs.len();
        if size > FETCH_MAX {
            if !matches!(&fetch.wanted, Wanted::Open { pflags, .. } if pflags.contains(OpenFlags::APPEND)) {
                return self.end_fetch(false);
            }
            fetch.base = size - KEPT_TAIL;
            fetch.next = fetch.base;
        }
        fetch.data.reserve((size - fetch.base) as usize);
        self.fetch_more(FETCH_WINDOW);
    }

    fn end_fetch(&mut self, complete: bool) {
        let Some(mut fetch) = self.fetch.take() else { return };
        let held = std::mem::take(&mut fetch.held);
        let complete = complete && !(fetch.base > 0 && fetch.data.is_empty());
        match fetch.wanted {
            Wanted::Open { id, pflags, attrs, raw, .. } => {
                let handle = fetch.handle;
                self.send_own(Then::Pass, |id| Packet::Close(Close { id, handle }));
                if complete {
                    self.kept.insert(fetch.path.clone(), Kept { base: fetch.base, data: fetch.data, attrs: fetch.attrs, refused: false });
                    self.open_kept_now(id, fetch.path, pflags, attrs);
                } else {
                    self.write_through(id, fetch.path, &raw);
                }
            }
            Wanted::Read { lasting } if complete => {
                let mut attrs = fetch.attrs;
                attrs.size = Some(fetch.data.len() as u64);
                let data = Bytes::from(fetch.data);
                if lasting {
                    self.whole = Some(Fresh::new(Whole { path: fetch.path, data: data.clone(), attrs: attrs.clone() }));
                }
                self.local.insert(fetch.handle, Local::Snapshot { data, attrs });
            }
            Wanted::Read { .. } => {}
        }
        for raw in held {
            self.from_client(raw);
        }
    }

    fn read(&mut self, id: u32, handle: &str, offset: u64, len: u32, raw: &Bytes) {
        let (base, data): (u64, &[u8]) = match self.local.get(handle) {
            None => return self.read_remote(id, handle, offset, len, raw),
            Some(Local::Snapshot { data, .. }) => (0, &data[..]),
            Some(Local::Kept { failed: Some(code), lines: None, .. }) => return self.status(id, *code),
            Some(Local::Kept { path, .. }) => match self.kept.get(path) {
                Some(kept) => (kept.base, &kept.data[..]),
                None => return self.status(id, StatusCode::Failure),
            },
            Some(Local::Dir(_)) => return self.status(id, StatusCode::Failure),
        };
        match offset.checked_sub(base) {
            Some(at) => self.send_part(id, data, at, len),
            None => self.forward(Some(id), raw, Then::Pass),
        }
    }

    fn send_part(&self, id: u32, data: &[u8], at: u64, len: u32) {
        match part(data, at, len) {
            Some(data) => self.reply(Packet::Data(Data { id, data: data.to_vec() })),
            None => self.status(id, StatusCode::Eof),
        }
    }

    fn read_remote(&mut self, id: u32, handle: &str, offset: u64, len: u32, raw: &Bytes) {
        if let Some(remote) = self.remote_files.get_mut(handle)
            && remote.reads_head(offset, len)
            && self.fetch.is_none()
        {
            let (path, lasting) = (remote.path.clone(), remote.current);
            return self.fetch_reader(handle.to_owned(), path, lasting, raw.clone());
        }
        self.forward(Some(id), raw, Then::Pass);
    }

    fn write(&mut self, id: u32, handle: String, offset: u64, data: &[u8], raw: &Bytes) {
        let act = match self.local.get_mut(&handle) {
            None => Act::Through(self.remote_files.get(&handle).map(|remote| remote.path.clone())),
            Some(Local::Kept { path, lines: Some(lines), failed: None, .. }) => match (self.kept.get_mut(path.as_str()), self.writeback.as_ref()) {
                (Some(kept), Some(paths)) => {
                    let written = kept.edit(|file| lines.write(paths, file, offset, data));
                    kept.touch();
                    if written.is_ok() { Act::Behind(path.clone()) } else { Act::Answer(StatusCode::Failure) }
                }
                _ => Act::Answer(StatusCode::Failure),
            },
            Some(Local::Kept { failed: Some(code), .. }) => Act::Answer(*code),
            Some(_) => Act::Answer(StatusCode::PermissionDenied),
        };
        self.act(id, raw, act);
    }

    fn used(&self, path: &str) -> bool {
        self.local.values().any(|local| matches!(local, Local::Kept { path: kept, failed: None, .. } if kept == path))
    }

    fn closed(&mut self, path: &str) {
        if self.kept.get(path).is_some_and(|kept| kept.refused) && !self.used(path) {
            self.kept.remove(path);
            self.forget(path);
        }
    }

    fn close(&mut self, id: u32, handle: String, raw: &Bytes) {
        if self.fetching(&handle) {
            self.end_fetch(false);
        }
        let act = match self.local.remove(&handle) {
            None => return self.forward(Some(id), raw, Then::Close(handle)),
            Some(Local::Snapshot { .. }) if self.remote_files.contains_key(&handle) => return self.forward(Some(id), raw, Then::Close(handle)),
            Some(Local::Kept { path, lines: Some(mut lines), failed, .. }) => {
                if let (Some(kept), Some(paths)) = (self.kept.get_mut(&path), self.writeback.as_ref()) {
                    let before = kept.data.len();
                    let _ = kept.edit(|file| lines.flush(paths, file, true));
                    if kept.data.len() != before {
                        kept.touch();
                    }
                }
                self.closed(&path);
                self.forward(None, raw, Then::Behind(path));
                return self.status(id, failed.unwrap_or(StatusCode::Ok));
            }
            Some(Local::Kept { path, through, .. }) => {
                self.closed(&path);
                if through {
                    self.forward(None, raw, Then::Pass);
                }
                return self.status(id, StatusCode::Ok);
            }
            Some(_) => Act::Answer(StatusCode::Ok),
        };
        self.act(id, raw, act);
    }

    fn fsetstat(&mut self, id: u32, handle: String, attrs: &FileAttributes, raw: &Bytes) {
        let act = match self.local.get_mut(&handle) {
            None => Act::Through(self.remote_files.get(&handle).map(|remote| remote.path.clone())),
            Some(Local::Kept { path, lines: Some(lines), failed: None, .. }) => {
                if let Some(kept) = self.kept.get_mut(path.as_str()) {
                    if let Some(size) = attrs.size {
                        lines.truncate(size);
                        kept.resize(size);
                        kept.touch();
                    }
                    if let Some(mtime) = attrs.mtime {
                        kept.attrs.mtime = Some(mtime);
                    }
                }
                Act::Behind(path.clone())
            }
            Some(Local::Kept { failed: Some(code), .. }) => Act::Answer(*code),
            Some(Local::Kept { lines: None, .. }) if attrs.size.is_none() => Act::Answer(StatusCode::Ok),
            Some(_) => Act::Answer(StatusCode::PermissionDenied),
        };
        self.act(id, raw, act);
    }

    fn act(&mut self, id: u32, raw: &Bytes, act: Act) {
        match act {
            Act::Behind(path) => {
                self.forward(None, raw, Then::Behind(path));
                self.status(id, StatusCode::Ok);
            }
            Act::Answer(code) => self.status(id, code),
            Act::Through(path) => {
                if let Some(path) = &path {
                    self.forget(path);
                }
                self.forward(Some(id), raw, Then::Changed { forget: path.into_iter().collect(), below: false, kept: KeptChange::None });
            }
        }
    }

    fn setstat(&mut self, id: u32, path: String, attrs: &FileAttributes, raw: &Bytes) {
        let Some(kept) = self.kept.get_mut(&path) else {
            if attrs.size.is_none()
                && let Some(whole) = self.whole.as_mut().filter(|whole| whole.value.path == path)
            {
                whole.value.attrs.mtime = attrs.mtime.or(whole.value.attrs.mtime);
                self.epoch += 1;
                self.cache.forget(&path);
                return self.forward(Some(id), raw, Then::Touched(path));
            }
            return self.change(id, raw, vec![path], false, KeptChange::None);
        };
        if let Some(size) = attrs.size {
            kept.resize(size);
            kept.touch();
        }
        if let Some(mtime) = attrs.mtime {
            kept.attrs.mtime = Some(mtime);
        }
        if let Some(mode) = attrs.permissions {
            kept.attrs.permissions = Some(0o100000 | (mode & 0o7777));
        }
        self.forward(None, raw, Then::Behind(path));
        self.status(id, StatusCode::Ok);
    }

    fn change(&mut self, id: u32, raw: &Bytes, paths: Vec<String>, below: bool, kept: KeptChange) {
        self.forget_all(&paths, below);
        self.forward(Some(id), raw, Then::Changed { forget: paths, below, kept });
    }

    fn forget_all(&mut self, paths: &[String], below: bool) {
        self.epoch += 1;
        for path in paths {
            if below { self.cache.forget_below(path) } else { self.cache.forget(path) }
            self.drop_whole(|whole| whole == path || (below && whole.strip_prefix(path.as_str()).is_some_and(|rest| rest.starts_with('/'))));
        }
    }

    fn rename_kept(&mut self, from: &str, to: &str) {
        let inside = |p: &str| p == from || p.strip_prefix(from).is_some_and(|rest| rest.starts_with('/'));
        let moved: Vec<String> = self.kept.keys().filter(|p| inside(p)).cloned().collect();
        self.kept.remove(to);
        for path in moved {
            if let Some(kept) = self.kept.remove(&path) {
                self.kept.insert(format!("{to}{}", &path[from.len()..]), kept);
            }
        }
        for local in self.local.values_mut() {
            if let Local::Kept { path, .. } = local
                && inside(path)
            {
                *path = format!("{to}{}", &path[from.len()..]);
            }
        }
        for pending in self.pending.values_mut() {
            if let Then::Behind(path) = &mut pending.then
                && inside(path)
            {
                *path = format!("{to}{}", &path[from.len()..]);
            }
        }
    }

    fn from_server(&mut self, raw: Bytes) {
        if raw.first() == Some(&SSH_FXP_VERSION) {
            if let Ok(Packet::Version(version)) = Packet::try_from(&mut raw.clone()) {
                self.version.get_or_insert((version.version, version.extensions));
                if std::mem::take(&mut self.client_waits) {
                    self.init();
                }
            }
            return;
        }
        if raw.len() < 5 {
            return;
        }
        let id = u32::from_be_bytes(raw[1..5].try_into().expect("4 bytes"));
        let Some(pending) = self.pending.remove(&id) else { return };
        let packet = Packet::try_from(&mut raw.clone()).ok();
        let current = pending.epoch == self.epoch;
        match pending.then {
            Then::Refresh(held) => {
                let fresh = match &packet {
                    Some(Packet::ExtendedReply(reply)) if current => Warm::decode_with(&reply.data, |path| self.cache.contents.get(path).map(|entry| &entry.value[..])),
                    _ => None,
                };
                self.refreshing = false;
                self.refresh_due = (!matches!(status_of(&packet), StatusCode::OpUnsupported | StatusCode::PermissionDenied)).then(|| Instant::now() + TTL);
                self.epoch += 1;
                self.drop_whole(|_| true);
                self.cache = fresh.map(|warm| Cache::load(warm, false).0).unwrap_or_default();
                self.from_client(held);
            }
            Then::Pass => {}
            Then::Lstat(path) => match &packet {
                Some(Packet::Attrs(attrs)) if current => {
                    self.cache.attrs.insert(path, Fresh::new(Some(attrs.attrs.clone())));
                }
                Some(Packet::Status(s)) if current && s.status_code == StatusCode::NoSuchFile => {
                    self.cache.attrs.insert(path, Fresh::new(None));
                }
                _ => {}
            },
            Then::OpenDir(path) => {
                if let Some(Packet::Handle(h)) = &packet {
                    self.remote_dirs.insert(h.handle.clone(), (path, vec![], pending.epoch));
                }
            }
            Then::ReadDir(handle) => match &packet {
                Some(Packet::Name(name)) => {
                    if let Some((_, files, _)) = self.remote_dirs.get_mut(&handle) {
                        files.extend(name.files.iter().cloned());
                    }
                }
                Some(Packet::Status(s)) if s.status_code == StatusCode::Eof => {
                    if let Some((path, files, epoch)) = self.remote_dirs.remove(&handle)
                        && epoch == self.epoch
                    {
                        self.cache.listings.insert(path, Fresh::new(files));
                    }
                }
                _ => {
                    self.remote_dirs.remove(&handle);
                }
            },
            Then::Open { path, writes } => {
                if let Some(Packet::Handle(h)) = &packet {
                    let head = (!writes && self.writeback.is_some() && is_transcript(&path)).then_some(0);
                    self.remote_files.insert(h.handle.clone(), Remote { path: path.clone(), writes, head, current: true });
                }
                if writes {
                    self.forget(&path);
                }
            }
            Then::Close(handle) => {
                self.remote_dirs.remove(&handle);
                if let Some(Remote { path, writes: true, .. }) = self.remote_files.remove(&handle) {
                    self.forget(&path);
                }
            }
            Then::Changed { forget, below, kept } => {
                self.forget_all(&forget, below);
                if is_ok(&packet) {
                    match kept {
                        KeptChange::None => {}
                        KeptChange::Remove(path) => {
                            self.kept.remove(&path);
                        }
                        KeptChange::Rename(from, to) => self.rename_kept(&from, &to),
                    }
                }
            }
            Then::MadeDir(path) => {
                self.forget(&path);
                if is_ok(&packet) {
                    self.cache.listings.insert(path, Fresh::new(vec![]));
                }
            }
            Then::Behind(path) => {
                if !is_ok(&packet) {
                    self.fail(&path, status_of(&packet));
                }
            }
            Then::Opened { handle, path, writes } => {
                if !is_ok(&packet) {
                    let code = status_of(&packet);
                    if writes {
                        self.fail(&path, code);
                    } else {
                        if let Some(Local::Kept { failed, .. }) = self.local.get_mut(&handle) {
                            failed.get_or_insert(code);
                        }
                        if !self.used(&path) {
                            self.kept.remove(&path);
                            self.forget(&path);
                        } else if let Some(kept) = self.kept.get_mut(&path) {
                            kept.refused = true;
                        }
                    }
                }
            }
            Then::FetchOpen(handle) => {
                if !is_ok(&packet) && self.fetching(&handle) {
                    self.end_fetch(false);
                }
            }
            Then::FetchRead(handle, offset) => {
                if self.fetching(&handle) {
                    self.fetched(offset, packet);
                }
            }
            Then::FetchStat(handle) => {
                if self.fetching(&handle) {
                    self.fetch_stat(packet);
                }
            }
            Then::FetchDigest(handle) => {
                if self.fetching(&handle) {
                    self.fetch_digest(packet);
                }
            }
            Then::Touched(path) => {
                self.epoch += 1;
                self.cache.forget(&path);
                if !is_ok(&packet) {
                    self.drop_whole(|whole| whole == path);
                }
            }
        }
        if let Some(client) = pending.client {
            let _ = self.to_client.send(with_id(&raw, client));
        }
    }
}

async fn read_packets(mut input: impl AsyncRead + Unpin, packets: mpsc::UnboundedSender<Bytes>) {
    loop {
        let Ok(len) = input.read_u32().await else { return };
        if len == 0 || len > MAX_PACKET {
            return;
        }
        let mut packet = vec![0u8; len as usize];
        if input.read_exact(&mut packet).await.is_err() || packets.send(Bytes::from(packet)).is_err() {
            return;
        }
    }
}

async fn write_packets(mut output: impl AsyncWrite + Unpin, mut packets: mpsc::UnboundedReceiver<Bytes>, queue: Option<Arc<Queue>>) {
    while let Some(first) = packets.recv().await {
        let mut written = first.len();
        let mut ok = output.write_all(&first).await.is_ok();
        while ok && let Ok(more) = packets.try_recv() {
            written += more.len();
            ok = output.write_all(&more).await.is_ok();
        }
        if !ok || output.flush().await.is_err() {
            return;
        }
        if let Some(queue) = &queue {
            queue.bytes.fetch_sub(written, Ordering::Relaxed);
            queue.drained.notify_one();
        }
    }
}

pub async fn serve(args: &[String]) -> i32 {
    let (Some(socket), Some(warm_file)) = (args.first(), args.get(1)) else {
        eprintln!("claudette: __helper sftp <socket> <warm file> [--writeback|--refresh]");
        return 2;
    };
    let writeback = args[2..].iter().any(|a| a == "--writeback");
    let warm = std::fs::read(warm_file).ok().and_then(|bytes| Warm::decode(&bytes)).unwrap_or_default();
    let held = format!("{warm_file}.held");
    let _ = std::fs::rename(warm_file, &held);
    let code = relay(socket, warm, writeback, !writeback && args[2..].iter().any(|a| a == "--refresh")).await;
    let _ = std::fs::remove_file(held);
    std::process::exit(code)
}

async fn due(when: Option<Instant>) {
    match when {
        Some(when) => tokio::time::sleep_until(when).await,
        None => std::future::pending().await,
    }
}

async fn run(near: &mut Near, from_client: &mut mpsc::UnboundedReceiver<Bytes>, from_server: &mut mpsc::UnboundedReceiver<Bytes>, terminate: impl Future<Output = ()>) -> bool {
    tokio::pin!(terminate);
    let queue = near.queue.clone();
    let mut until: Option<Instant> = None;
    loop {
        let stale = near.whole.as_ref().map(|whole| whole.at + TTL);
        tokio::select! {
            packet = from_client.recv(), if until.is_none() && !near.congested() && !near.refreshing => match packet {
                Some(packet) => near.from_client(packet),
                None => {
                    near.client_left();
                    until = Some(Instant::now() + DRAIN);
                }
            },
            () = due(stale) => near.whole = None,
            () = queue.drained.notified(), if near.congested() => {}
            packet = from_server.recv() => match packet {
                Some(packet) => near.from_server(packet),
                None => return false,
            },
            () = due(until) => return false,
            () = &mut terminate => return true,
        }
        if until.is_some() && near.idle() {
            return false;
        }
    }
}

async fn relay(socket: &str, warm: Warm, writeback: bool, refresh: bool) -> i32 {
    let conn = match UnixStream::connect(socket).await {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!("claudette: cannot reach the local machine for a mount: {e}");
            return 1;
        }
    };
    let (server_read, server_write) = conn.into_split();
    let (to_client, client_out) = mpsc::unbounded_channel();
    let (to_server, server_out) = mpsc::unbounded_channel();
    let queue = Arc::new(Queue::default());
    let client_writer = tokio::spawn(write_packets(tokio::io::stdout(), client_out, None));
    let server_writer = tokio::spawn(write_packets(server_write, server_out, Some(queue.clone())));
    let (packets, mut from_client) = mpsc::unbounded_channel();
    tokio::spawn(read_packets(tokio::io::stdin(), packets));
    let (packets, mut from_server) = mpsc::unbounded_channel();
    tokio::spawn(read_packets(server_read, packets));

    let due = refresh.then(|| Instant::now() + TTL);
    let mut near = Near::new(warm, writeback, to_client, to_server, queue.clone());
    near.refresh_due = due;
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(_int), Ok(_hup)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt()), signal(SignalKind::hangup())) else { return 1 };
    let terminated = run(&mut near, &mut from_client, &mut from_server, async {
        term.recv().await;
    })
    .await;
    if !terminated && near.behind() {
        eprintln!("claudette: the end of the session's transcript may not have reached the local machine");
    }
    if std::io::stderr().is_terminal()
        && let Some(warning) = &near.warning
    {
        eprintln!("{warning}");
    }
    drop(near);
    if terminated {
        let _ = tokio::time::timeout(Duration::from_secs(1), server_writer).await;
        return 143;
    }
    let _ = client_writer.await;
    let _ = server_writer.await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount::warm::{Plan, snapshot};
    use russh_sftp::protocol::{FSetStat, Lstat, MkDir, Open, Remove, Rename, SetStat, Write};
    use tokio::io::DuplexStream;

    const APPEND: OpenFlags = OpenFlags::WRITE.union(OpenFlags::CREATE).union(OpenFlags::APPEND);

    struct Rig {
        near: Near,
        client: mpsc::UnboundedReceiver<Bytes>,
        server: mpsc::UnboundedReceiver<Bytes>,
        conn: DuplexStream,
        next: u32,
        reads: usize,
    }

    impl Rig {
        fn new(warm: Warm, writeback: bool, server: impl russh_sftp::server::Handler + Send + 'static) -> Rig {
            let (conn, end) = tokio::io::duplex(1 << 22);
            tokio::spawn(russh_sftp::server::run(end, server));
            let (to_client, client) = mpsc::unbounded_channel();
            let (to_server, server) = mpsc::unbounded_channel();
            Rig { near: Near::new(warm, writeback, to_client, to_server, Arc::default()), client, server, conn, next: 100, reads: 0 }
        }

        fn ask(&mut self, packet: impl FnOnce(u32) -> Packet) -> (u32, usize) {
            self.next += 1;
            let mut raw = Bytes::try_from(packet(self.next)).unwrap();
            let _ = raw.split_to(4);
            let before = self.server.len();
            self.near.from_client(raw);
            (self.next, self.server.len() - before)
        }

        async fn send(&mut self) {
            while let Ok(bytes) = self.server.try_recv() {
                self.reads += usize::from(matches!(Packet::try_from(&mut bytes.slice(4..)), Ok(Packet::Read(_))));
                self.conn.write_all(&bytes).await.unwrap();
            }
        }

        async fn step(&mut self) {
            self.send().await;
            let len = self.conn.read_u32().await.unwrap();
            let mut packet = vec![0u8; len as usize];
            self.conn.read_exact(&mut packet).await.unwrap();
            self.near.from_server(Bytes::from(packet));
        }

        async fn settle(&mut self) {
            loop {
                self.send().await;
                if self.near.idle() {
                    return;
                }
                self.step().await;
            }
        }

        fn answers(&mut self) -> Vec<Packet> {
            let mut out = vec![];
            while let Ok(mut bytes) = self.client.try_recv() {
                let _ = bytes.split_to(4);
                out.push(Packet::try_from(&mut bytes).unwrap());
            }
            out
        }

        fn answer(&mut self) -> Packet {
            let mut answers = self.answers();
            assert_eq!(answers.len(), 1, "{answers:?}");
            answers.remove(0)
        }
    }

    fn handle(packet: Packet) -> String {
        match packet {
            Packet::Handle(h) => h.handle,
            other => panic!("not a handle: {other:?}"),
        }
    }

    fn code(packet: Packet) -> StatusCode {
        match packet {
            Packet::Status(s) => s.status_code,
            other => panic!("not a status: {other:?}"),
        }
    }

    fn sessions(name: &str) -> (std::path::PathBuf, std::path::PathBuf, crate::mount::sftp::Sessions) {
        let base = std::env::temp_dir().join(format!("ct-near-{name}-{}", std::process::id()));
        let root = base.join("key");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::write(root.join("old.jsonl"), "{\"a\":1}\n").unwrap();
        let server = crate::mount::sftp::Sessions::new(&root, std::sync::Arc::new(PathMap::new(std::path::Path::new("/Users/me/app")))).unwrap();
        (base, root, server)
    }

    fn warm_of(server: &mut crate::mount::sftp::Sessions) -> Warm {
        let parts = PathMap::parts(std::path::Path::new("/Users/me/app"));
        Warm::decode(&snapshot(server, &Plan { list: &["/"], tree: &["/memory"], files: vec![] }, Some(&parts))).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn user_files_are_revalidated_together_after_ten_seconds() {
        let dir = std::env::temp_dir().join(format!("ct-refresh-{}", std::process::id()));
        let commands = dir.join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        for name in ["same", "edit", "gone"] {
            std::fs::write(commands.join(format!("{name}.md")), "old").unwrap();
        }
        let mut server = crate::mount::sftp::UserContent::new(&dir).unwrap();
        let plan = Plan { tree: &["/"], files: server.warm_files(), ..Default::default() };
        let mut rig = Rig::new(Warm::decode(&snapshot(&mut server, &plan, None)).unwrap(), false, server);
        rig.near.refresh_due = Some(Instant::now() + TTL);
        rig.settle().await;
        std::fs::write(commands.join("edit.md"), "new").unwrap();
        std::fs::write(commands.join("added.md"), "add").unwrap();
        std::fs::remove_file(commands.join("gone.md")).unwrap();
        let lookup = |id| Packet::Lstat(Lstat { id, path: "/.claude/commands/gone.md".into() });
        let short = Duration::from_millis(1);
        tokio::time::advance(TTL - short).await;
        assert_eq!(rig.ask(lookup).1, 0);
        assert!(matches!(rig.answer(), Packet::Attrs(_)));
        tokio::time::advance(short).await;
        assert_eq!(rig.ask(lookup).1, 1);
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile);
        for (name, expected) in [("same", "old"), ("edit", "new"), ("added", "add")] {
            let filename = format!("/.claude/commands/{name}.md");
            assert_eq!(rig.ask(|id| Packet::Open(Open { id, filename, pflags: OpenFlags::READ, attrs: FileAttributes::empty() })).1, 0);
            let h = handle(rig.answer());
            assert_eq!(rig.ask(|id| Packet::Read(Read { id, handle: h, offset: 0, len: 100 })).1, 0);
            assert!(matches!(rig.answer(), Packet::Data(d) if d.data == expected.as_bytes()));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsupported_refresh_falls_back_to_the_server() {
        let (base, root, mut server) = sessions("no-refresh");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, false, server);
        rig.near.refresh_due = Some(Instant::now() + TTL);
        rig.settle().await;
        std::fs::remove_file(root.join("old.jsonl")).unwrap();
        tokio::time::advance(TTL).await;
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile);
        assert!(rig.near.refresh_due.is_none());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn transcripts_are_written_behind_and_end_up_as_the_laptop_writes_them() {
        let (base, root, mut server) = sessions("behind");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let remote = format!("/home/remote/{}", crate::mount::workdir::remote_workdir(std::path::Path::new("/Users/me/app")));
        let line = format!("{{\"cwd\":\"{remote}\",\"file\":\"{remote}/src/a.rs\"}}\n");
        let mapped = "{\"cwd\":\"/Users/me/app\",\"file\":\"/Users/me/app/src/a.rs\"}\n";

        rig.ask(|_| Packet::Init(Init { version: 3, extensions: HashMap::new() }));
        assert!(matches!(rig.answer(), Packet::Version(_)));
        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/s.jsonl".into() }));
        assert_eq!((code(rig.answer()), sent), (StatusCode::NoSuchFile, 0));

        let mut behind = 0;
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/s.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        behind += sent;
        let h = handle(rig.answer());
        let (first, second) = line.split_at(20);
        for part in [first, second] {
            let (_, sent) = rig.ask(|id| Packet::Write(Write { id, handle: h.clone(), offset: 0, data: part.as_bytes().to_vec() }));
            behind += sent;
            assert_eq!(code(rig.answer()), StatusCode::Ok);
        }
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/s.jsonl".into() }));
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(mapped.len() as u64)));
        let (_, sent) = rig.ask(|id| Packet::Close(Close { id, handle: h }));
        behind += sent;
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        assert_eq!(behind, 4, "the open, two writes and the close");

        rig.ask(|id| Packet::Open(Open { id, filename: "/s.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        let r = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: r, offset: 0, len: 4096 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == mapped.as_bytes()));
        assert_eq!(sent, 0);

        rig.settle().await;
        assert!(rig.answers().is_empty(), "the laptop's answers to writes behind are not passed on");
        assert_eq!(std::fs::read_to_string(root.join("s.jsonl")).unwrap(), mapped);

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        assert!(rig.answers().is_empty(), "the open waits for the fetch");
        rig.settle().await;
        let h = handle(rig.answer());
        rig.ask(|id| Packet::Write(Write { id, handle: h.clone(), offset: 8, data: line.as_bytes().to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.ask(|id| Packet::Close(Close { id, handle: h }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.settle().await;
        let laptop = std::fs::read_to_string(root.join("old.jsonl")).unwrap();
        assert_eq!(laptop, format!("{{\"a\":1}}\n{mapped}"));
        assert_eq!(rig.near.kept["/old.jsonl"].data, laptop.as_bytes());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn what_is_learned_answers_until_a_change_through_the_mount_drops_it() {
        let (base, root, mut server) = sessions("cache");
        std::fs::write(root.join("memory/MEMORY.md"), "remember").unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, false, server);
        rig.settle().await;

        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/memory/MEMORY.md".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        let h = handle(rig.answer());
        rig.ask(|id| Packet::Read(Read { id, handle: h, offset: 0, len: 100 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == b"remember"));
        let (_, sent2) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/memory/other.md".into() }));
        assert_eq!((code(rig.answer()), sent + sent2), (StatusCode::NoSuchFile, 0));

        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/x"), "x").unwrap();
        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/sub/x".into() }));
        assert_eq!(sent, 1);
        rig.settle().await;
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/sub/x".into() }));
        assert_eq!(sent, 0);
        rig.answers();

        rig.ask(|id| Packet::SetStat(SetStat { id, path: "/sub/x".into(), attrs: FileAttributes { size: Some(0), ..FileAttributes::default() } }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/sub/x".into() }));
        assert_eq!(sent, 1);
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(0)));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_the_laptop_refuses_to_open_is_not_kept() {
        let (base, root, mut server) = sessions("refused");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        std::fs::remove_dir_all(root.join("memory")).unwrap();
        rig.ask(|id| Packet::Open(Open { id, filename: "/memory/s.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        let h = handle(rig.answer());
        rig.settle().await;

        rig.ask(|id| Packet::Write(Write { id, handle: h, offset: 0, data: b"{}\n".to_vec() }));
        assert_ne!(code(rig.answer()), StatusCode::Ok);
        assert!(rig.near.warning.is_some(), "and claudette says the transcript could not be saved");
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/memory/s.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile);

        let _open = opened(&mut rig, "/old.jsonl", APPEND).await;
        std::fs::remove_file(root.join("old.jsonl")).unwrap();
        std::fs::create_dir(root.join("old.jsonl")).unwrap();
        opened(&mut rig, "/old.jsonl", APPEND).await;
        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
        assert_eq!(sent, 1, "a refused open to write drops the copy though another handle is on it, and the laptop is asked");
        rig.settle().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_larger_than_one_read_is_fetched_whole_even_if_it_grew() {
        let (base, root, mut server) = sessions("fetch");
        let lines = |from: usize, to: usize| (from..to).map(|i| format!("{{\"n\":{i}}}\n")).collect::<String>();
        std::fs::write(root.join("old.jsonl"), lines(0, 300_000)).unwrap();
        let warm = warm_of(&mut server);
        let mut file = std::fs::OpenOptions::new().append(true).open(root.join("old.jsonl")).unwrap();
        std::io::Write::write_all(&mut file, lines(300_000, 400_000).as_bytes()).unwrap();
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        assert!(rig.answers().is_empty(), "the open waits for the fetch");
        rig.settle().await;
        handle(rig.answer());
        assert!(rig.near.kept["/old.jsonl"].data == std::fs::read(root.join("old.jsonl")).unwrap(), "kept as the laptop has it");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_read_from_its_start_is_fetched_once_its_first_part_is_asked_for_and_holds_up_nothing_else() {
        let (base, root, mut server) = sessions("ahead");
        let content: String = (0..300_000).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        std::fs::write(root.join("old.jsonl"), &content).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let far = WHOLE_READ * 2;
        let part = |at: u64, len: usize| content.as_bytes()[at as usize..at as usize + len].to_vec();
        let line = b"{\"n\":-1}\n";

        rig.ask(|id| Packet::Open(Open { id, filename: "/own.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        let own = handle(rig.answer());
        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let h = handle(rig.answer());
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: (WHOLE_READ - PAGE) as u32 }));
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: far, len: 16 }));
        assert_eq!(sent, 1, "one page short of the first part: still read from the laptop");
        rig.settle().await;
        rig.answers();

        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: WHOLE_READ - PAGE, len: 1 }));
        assert!(rig.answers().is_empty(), "the read waits for the fetch");
        rig.ask(|id| Packet::Write(Write { id, handle: own.clone(), offset: 0, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok, "a write to another transcript is answered while the fetch runs");
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == part(WHOLE_READ - PAGE, 1)));
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: far, len: 16 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == part(far, 16)));
        assert_eq!(sent, 0, "read here from then on");
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        handle(rig.answer());
        assert_eq!(sent, 0, "and opened here again while the copy is fresh");

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let a = handle(rig.answer());
        rig.ask(|id| Packet::Write(Write { id, handle: a.clone(), offset: content.len() as u64, data: line.to_vec() }));
        rig.ask(|id| Packet::Close(Close { id, handle: a }));
        rig.settle().await;
        rig.answers();
        assert_eq!(std::fs::read(root.join("old.jsonl")).unwrap(), [content.as_bytes(), line].concat());
        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        let again = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: again, offset: content.len() as u64, len: 64 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == line));
        assert_eq!(sent, 0, "the unchanged copy serves the appended transcript");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_is_fetched_on_reading_up_to_the_copy_limit_and_not_past_it() {
        let (base, root, mut server) = sessions("whole");
        for (name, size) in [("at.jsonl", WHOLE_MAX), ("past.jsonl", WHOLE_MAX + 1)] {
            std::fs::File::create(root.join(name)).unwrap().set_len(size).unwrap();
        }
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        for (name, later) in [("/at.jsonl", 0), ("/past.jsonl", 1)] {
            rig.ask(|id| Packet::Open(Open { id, filename: name.into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
            rig.settle().await;
            let h = handle(rig.answer());
            rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: WHOLE_READ as u32 }));
            rig.settle().await;
            rig.answers();
            let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: WHOLE_MAX - 8, len: 8 }));
            assert_eq!(sent, later, "{name}");
            rig.settle().await;
            assert!(matches!(rig.answer(), Packet::Data(d) if d.data == [0u8; 8]));
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_past_the_fetch_limit_is_appended_to_behind_with_only_its_end_kept() {
        let (base, root, mut server) = sessions("tail");
        for (name, size) in [("at.jsonl", FETCH_MAX), ("past.jsonl", FETCH_MAX + 1), ("grew.jsonl", FETCH_MAX), ("outgrew.jsonl", FETCH_MAX), ("through.jsonl", FETCH_MAX + 1)] {
            std::fs::File::create(root.join(name)).unwrap().set_len(size).unwrap();
        }
        let grew = FETCH_MAX + 5;
        let warm = warm_of(&mut server);
        for name in ["grew.jsonl", "outgrew.jsonl"] {
            std::fs::File::options().write(true).open(root.join(name)).unwrap().set_len(grew).unwrap();
        }
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let line = b"{\"n\":1}\n";

        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/at.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        assert_eq!(sent, 2, "its open and its size are asked for, and no hash when nothing was fetched");
        rig.settle().await;
        let at = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: at, offset: 0, len: 8 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == [0u8; 8]));
        assert_eq!(sent, 0, "at the limit the whole transcript is kept");

        rig.ask(|id| Packet::Open(Open { id, filename: "/past.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let h = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Write(Write { id, handle: h.clone(), offset: FETCH_MAX + 1, data: line.to_vec() }));
        assert_eq!((code(rig.answer()), sent), (StatusCode::Ok, 1), "answered here and sent behind");
        rig.ask(|id| Packet::Close(Close { id, handle: h }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);

        rig.ask(|id| Packet::Open(Open { id, filename: "/past.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        let r = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: FETCH_MAX + 1, len: 64 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == line));
        assert_eq!(sent, 0, "the end is read here");
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: 0, len: 8 }));
        assert_eq!(sent, 1, "the start is read from the laptop");
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == [0u8; 8]));
        let (_, sent) = rig.ask(|id| Packet::Close(Close { id, handle: r }));
        assert_eq!(sent, 1, "the laptop's handle is closed too");
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.settle().await;

        let g = opened(&mut rig, "/grew.jsonl", APPEND).await;
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: g.clone(), offset: grew - KEPT_TAIL, len: 1 }));
        assert_eq!(sent, 0, "the last megabyte of the size the laptop has now is kept");
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: g, offset: grew - KEPT_TAIL - 1, len: 1 }));
        assert_eq!(sent, 1, "and nothing before it");
        rig.settle().await;
        rig.answers();
        opened(&mut rig, "/outgrew.jsonl", OpenFlags::READ.union(OpenFlags::WRITE)).await;
        assert!(!rig.near.kept.contains_key("/outgrew.jsonl"), "past the limit since claude last looked and not opened to append: written through");
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/through.jsonl".into() }));
        rig.settle().await;
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/through.jsonl".into(), pflags: OpenFlags::READ.union(OpenFlags::WRITE), attrs: FileAttributes::empty() }));
        assert_eq!(sent, 1, "known to be past the limit: opened on the laptop at once");
        rig.settle().await;
        rig.answers();
        assert!(!rig.near.kept.contains_key("/through.jsonl"));

        let size = FETCH_MAX + 1 + line.len() as u64;
        let kept_from = (FETCH_MAX + 1 - KEPT_TAIL) as usize;
        rig.ask(|id| Packet::Open(Open { id, filename: "/past.jsonl".into(), pflags: OpenFlags::READ.union(OpenFlags::WRITE), attrs: FileAttributes::empty() }));
        let w = handle(rig.answer());
        for (offset, data) in [(0, &b"{"[..]), (1, b"}"), (kept_from as u64 - 1, b"XY")] {
            rig.ask(|id| Packet::Write(Write { id, handle: w.clone(), offset, data: data.to_vec() }));
            assert_eq!(code(rig.answer()), StatusCode::Ok);
        }
        rig.ask(|id| Packet::Close(Close { id, handle: w }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.settle().await;
        let laptop = std::fs::read(root.join("past.jsonl")).unwrap();
        assert_eq!((&laptop[..2], &laptop[kept_from - 1..kept_from + 1], laptop.len() as u64), (&b"{}"[..], &b"XY"[..], size), "writes before the kept end land where claude put them");
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/past.jsonl".into() }));
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(laptop.len() as u64)), "claude is told the size the laptop has");
        rig.ask(|id| Packet::Open(Open { id, filename: "/past.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        let r = handle(rig.answer());
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: kept_from as u64, len: 2 << 20 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == laptop[kept_from..]), "and reads the end as the laptop has it");
        assert_eq!(sent, 0);

        let w = opened(&mut rig, "/past.jsonl", APPEND).await;
        std::fs::remove_file(root.join("past.jsonl")).unwrap();
        let gone = opened(&mut rig, "/past.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: gone, offset: size, len: 1 }));
        assert!(matches!(rig.answer(), Packet::Status(_)), "an open the laptop refused reads nothing from the copy");
        let (_, sent) = rig.ask(|id| Packet::Write(Write { id, handle: w.clone(), offset: laptop.len() as u64, data: line.to_vec() }));
        assert_eq!((code(rig.answer()), sent), (StatusCode::Ok, 1), "a handle that was open goes on writing behind");
        rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: laptop.len() as u64, len: 64 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == line), "and one that was open goes on reading");
        assert!(rig.near.warning.is_none(), "with no notice");
        rig.ask(|id| Packet::Close(Close { id, handle: w }));
        rig.answers();
        rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: laptop.len() as u64, len: 64 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == line), "also after the other one closed");
        rig.ask(|id| Packet::Close(Close { id, handle: r }));
        rig.settle().await;
        rig.answers();
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/past.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile, "once those handles are closed the copy is gone and the laptop answers again");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_that_changed_after_claude_read_it_is_appended_to_as_the_laptop_has_it() {
        let (base, root, mut server) = sessions("stale");
        let content: String = (0..300_000).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        std::fs::write(root.join("old.jsonl"), &content).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let r = handle(rig.answer());
        rig.ask(|id| Packet::Read(Read { id, handle: r.clone(), offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        rig.answers();
        rig.ask(|id| Packet::Close(Close { id, handle: r }));
        rig.settle().await;
        rig.answers();
        let mut other = std::fs::OpenOptions::new().append(true).open(root.join("old.jsonl")).unwrap();
        std::io::Write::write_all(&mut other, b"{\"other\":1}\n").unwrap();

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let h = handle(rig.answer());
        rig.ask(|id| Packet::Write(Write { id, handle: h.clone(), offset: 0, data: b"{\"ours\":1}\n".to_vec() }));
        rig.ask(|id| Packet::Close(Close { id, handle: h }));
        rig.settle().await;
        rig.answers();
        let laptop = std::fs::read_to_string(root.join("old.jsonl")).unwrap();
        assert_eq!(laptop.len(), content.len() + 23);
        assert!(laptop.ends_with("{\"other\":1}\n{\"ours\":1}\n"));
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(laptop.len() as u64)), "claude is told the size the laptop has");
        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let r = handle(rig.answer());
        rig.ask(|id| Packet::Read(Read { id, handle: r, offset: content.len() as u64, len: 64 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == b"{\"other\":1}\n{\"ours\":1}\n"), "and reads the other session's line before its own");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn requests_held_by_one_fetch_are_not_overtaken_when_the_next_fetch_starts() {
        let (base, root, mut server) = sessions("order");
        let content: String = (0..300_000).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        std::fs::write(root.join("big.jsonl"), &content).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        rig.ask(|id| Packet::Open(Open { id, filename: "/own.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        let own = handle(rig.answer());
        rig.ask(|id| Packet::Open(Open { id, filename: "/big.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let h = handle(rig.answer());
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: (WHOLE_READ - PAGE) as u32 }));
        rig.settle().await;
        rig.answers();

        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: WHOLE_READ - PAGE, len: 1 }));
        rig.ask(|id| Packet::Write(Write { id, handle: own.clone(), offset: 0, data: b"{\"n\":1}\n".to_vec() }));
        while !matches!(rig.near.fetch, Some(Fetch { wanted: Wanted::Read { .. }, .. })) {
            rig.step().await;
        }
        rig.ask(|id| Packet::Write(Write { id, handle: own.clone(), offset: 8, data: b"{\"n\":2}\n".to_vec() }));
        rig.ask(|id| Packet::Close(Close { id, handle: own }));
        rig.settle().await;
        assert_eq!(std::fs::read_to_string(root.join("own.jsonl")).unwrap(), "{\"n\":1}\n{\"n\":2}\n");
        std::fs::remove_dir_all(base).unwrap();
    }

    fn numbered(lines: usize) -> String {
        (0..lines).map(|i| format!("{{\"n\":{i}}}\n")).collect()
    }

    async fn opened(rig: &mut Rig, path: &str, pflags: OpenFlags) -> String {
        rig.ask(|id| Packet::Open(Open { id, filename: path.into(), pflags, attrs: FileAttributes::empty() }));
        rig.settle().await;
        handle(rig.answer())
    }

    async fn read_from_its_start(rig: &mut Rig, path: &str) -> String {
        let h = opened(rig, path, OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        rig.answers();
        h
    }

    #[tokio::test]
    async fn a_fetch_keeps_a_few_reads_on_the_way_and_holds_only_its_own_reader() {
        let (base, root, mut server) = sessions("window");
        let content = numbered(300_000);
        std::fs::write(root.join("big.jsonl"), &content).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let h = opened(&mut rig, "/big.jsonl", OpenFlags::READ).await;
        let other = opened(&mut rig, "/old.jsonl", OpenFlags::READ).await;

        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: WHOLE_READ as u32 }));
        assert_eq!(sent as u64, 1 + FETCH_WINDOW, "its size and the first reads are asked for");
        let (_, sent) = rig.ask(|id| Packet::Fstat(Fstat { id, handle: h.clone() }));
        assert_eq!(sent, 0, "the reader's own requests wait");
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: other, offset: 0, len: 64 }));
        assert_eq!(sent, 1, "another file's read goes on");
        assert!(rig.answers().is_empty());
        rig.step().await;
        assert_eq!(rig.server.len(), 0, "the size's answer asks for nothing more");
        rig.step().await;
        assert_eq!(rig.server.len(), 1, "each read answered asks for one more");
        rig.settle().await;
        assert_eq!(rig.reads as u64, 1 + FETCH_WINDOW + content.len() as u64 / u64::from(FETCH_CHUNK), "one read for the other file, then one more for each full part answered");
        let answers = rig.answers();
        assert!(
            matches!(&answers[..], [Packet::Data(o), Packet::Data(d), Packet::Attrs(a)] if o.data == b"{\"a\":1}\n" && d.data == content.as_bytes()[..WHOLE_READ as usize] && a.attrs.size == Some(content.len() as u64)),
            "the other read, then the reader's read and size from what was fetched"
        );
        let (_, sent) = rig.ask(|id| Packet::Close(Close { id, handle: h }));
        assert_eq!(sent, 1, "the laptop's handle is closed");
        rig.settle().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_read_fetched_answers_later_opens_for_ten_seconds_and_is_dropped_then() {
        let (base, root, mut server) = sessions("fresh");
        std::fs::write(root.join("big.jsonl"), numbered(300_000)).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let open = |id| Packet::Open(Open { id, filename: "/big.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() });
        let short = Duration::from_millis(1);

        read_from_its_start(&mut rig, "/big.jsonl").await;
        tokio::time::advance(TTL - short).await;
        let (_, sent) = rig.ask(open);
        assert_eq!(sent, 0, "just before 10 s");
        tokio::time::advance(short).await;
        let (_, sent) = rig.ask(open);
        assert_eq!(sent, 1, "at 10 s the laptop is asked again");
        rig.settle().await;
        rig.answers();

        read_from_its_start(&mut rig, "/big.jsonl").await;
        let (_client, mut from_client) = mpsc::unbounded_channel();
        let (_server, mut from_server) = mpsc::unbounded_channel();
        assert!(tokio::time::timeout(TTL - short, run(&mut rig.near, &mut from_client, &mut from_server, std::future::pending())).await.is_err());
        assert!(rig.near.whole.is_some(), "kept just before 10 s");
        assert!(tokio::time::timeout(short, run(&mut rig.near, &mut from_client, &mut from_server, std::future::pending())).await.is_err());
        assert!(rig.near.whole.is_none(), "dropped at 10 s with no request made");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn what_a_read_fetched_becomes_the_copy_only_while_the_laptop_has_the_same_file() {
        for (name, touched, changed, restored) in [("same", false, false, false), ("touched", true, false, false), ("changed", false, true, false), ("changed-touched", true, true, false), ("changed-same-time", false, true, true)] {
            let (base, root, mut server) = sessions(name);
            let path = root.join("big.jsonl");
            let then = SystemTime::now() - Duration::from_secs(100);
            std::fs::write(&path, numbered(300_000)).unwrap();
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(then).unwrap();
            let warm = warm_of(&mut server);
            let mut rig = Rig::new(warm, true, server);
            rig.settle().await;
            let r = read_from_its_start(&mut rig, "/big.jsonl").await;
            rig.ask(|id| Packet::Close(Close { id, handle: r }));
            rig.settle().await;
            rig.answers();
            if changed {
                let mut file = std::fs::File::options().write(true).open(&path).unwrap();
                std::io::Write::write_all(&mut file, b"[").unwrap();
                if restored {
                    file.set_modified(then).unwrap();
                }
            }
            if touched {
                let now = unix_now();
                rig.ask(|id| Packet::SetStat(SetStat { id, path: "/big.jsonl".into(), attrs: FileAttributes { atime: Some(now), mtime: Some(now), ..FileAttributes::empty() } }));
                rig.settle().await;
                assert_eq!(code(rig.answer()), StatusCode::Ok);
                if !changed {
                    let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/big.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
                    let seen = handle(rig.answer());
                    rig.ask(|id| Packet::Fstat(Fstat { id, handle: seen }));
                    assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.mtime == Some(now)), "{name}: an open in between shows the time claude set");
                    assert_eq!(sent, 0);
                }
            }

            let before = rig.reads;
            opened(&mut rig, "/big.jsonl", APPEND).await;
            let fetched = rig.reads - before;
            let r = opened(&mut rig, "/big.jsonl", OpenFlags::READ).await;
            let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: r, offset: 0, len: 1 }));
            rig.settle().await;
            assert!(matches!(rig.answer(), Packet::Data(d) if d.data == if changed { b"[" } else { b"{" }), "{name}: claude reads the laptop's file");
            if changed {
                assert!(fetched > 0 && sent == 0, "{name}: the transcript is fetched again and kept");
            } else {
                assert_eq!((fetched, sent), (0, 0), "{name}: what was fetched is the copy, with nothing read again");
            }
            std::fs::remove_dir_all(base).unwrap();
        }
    }

    #[tokio::test]
    async fn a_change_during_a_fetch_costs_the_reader_nothing_and_later_opens_only_if_it_is_to_that_transcript() {
        let (base, root, mut server) = sessions("during");
        let content = numbered(300_000);
        for name in ["a.jsonl", "b.jsonl"] {
            std::fs::write(root.join(name), &content).unwrap();
        }
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        for (path, elsewhere) in [("/a.jsonl", true), ("/b.jsonl", false)] {
            let h = opened(&mut rig, path, OpenFlags::READ).await;
            rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: WHOLE_READ as u32 }));
            if elsewhere {
                rig.ask(|id| Packet::MkDir(MkDir { id, path: "/elsewhere".into(), attrs: FileAttributes::empty() }));
            } else {
                rig.ask(|id| Packet::SetStat(SetStat { id, path: path.into(), attrs: FileAttributes { permissions: Some(0o600), ..FileAttributes::empty() } }));
            }
            rig.settle().await;
            assert!(rig.answers().iter().any(|a| matches!(a, Packet::Data(d) if d.data == content.as_bytes()[..WHOLE_READ as usize])), "{path}: the read is answered");
            let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: WHOLE_READ, len: 8 }));
            assert_eq!(sent, 0, "{path}: the reader is answered from what was fetched");
            rig.answers();
            let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: path.into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
            assert_eq!(sent, usize::from(!elsewhere), "{path}: a later open");
            rig.settle().await;
            rig.answers();
        }
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/a.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        assert_eq!(sent, 1, "what one fetch left is dropped when the next starts");
        rig.settle().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn one_transcript_is_fetched_at_a_time_and_an_open_that_fetches_or_the_end_of_the_mount_stops_it() {
        let (base, root, mut server) = sessions("one");
        let content = numbered(300_000);
        for name in ["a.jsonl", "b.jsonl"] {
            std::fs::write(root.join(name), &content).unwrap();
        }
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let head = &content.as_bytes()[..WHOLE_READ as usize];

        let a = opened(&mut rig, "/a.jsonl", OpenFlags::READ).await;
        let b = opened(&mut rig, "/b.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: a, offset: 0, len: WHOLE_READ as u32 }));
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: b.clone(), offset: 0, len: WHOLE_READ as u32 }));
        assert_eq!(sent, 1, "a second reader is read from the laptop meanwhile");
        rig.settle().await;
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: b, offset: WHOLE_READ, len: 8 }));
        assert_eq!(sent, 1, "and goes on that way");
        rig.settle().await;
        rig.answers();

        let b = opened(&mut rig, "/b.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: b, offset: 0, len: WHOLE_READ as u32 }));
        rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
        rig.settle().await;
        let answers = rig.answers();
        let [Packet::Data(read), Packet::Handle(old)] = &answers[..] else { panic!("{answers:?}") };
        assert!(read.data == head, "the held read is answered by the laptop, then the open");
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: old.handle.clone(), offset: 0, len: 64 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == b"{\"a\":1}\n"), "the open's copy holds only its own transcript");
        assert_eq!(sent, 0);

        let b = opened(&mut rig, "/b.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: b.clone(), offset: 0, len: WHOLE_READ as u32 }));
        rig.ask(|id| Packet::Close(Close { id, handle: b }));
        rig.settle().await;
        let answers = rig.answers();
        assert!(matches!(&answers[..], [Packet::Data(d), Packet::Status(s)] if d.data == head && s.status_code == StatusCode::Ok), "a reader that closes has its read answered by the laptop first");

        let b = opened(&mut rig, "/b.jsonl", OpenFlags::READ).await;
        let before = rig.reads;
        rig.ask(|id| Packet::Read(Read { id, handle: b, offset: 0, len: WHOLE_READ as u32 }));
        let (client, mut from_client) = mpsc::unbounded_channel();
        let (_server, mut from_server) = mpsc::unbounded_channel();
        drop(client);
        let left = Instant::now();
        assert!(!run(&mut rig.near, &mut from_client, &mut from_server, std::future::pending()).await);
        assert_eq!(left.elapsed(), DRAIN, "answers that do not come are waited for 10 s, no less and no more");
        rig.settle().await;
        assert_eq!((rig.reads - before) as u64, FETCH_WINDOW, "nothing more is asked for once sshfs is gone");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_reader_keeps_the_file_it_opened_when_the_laptop_replaces_it() {
        let (base, root, mut server) = sessions("replaced");
        let content = numbered(300_000);
        std::fs::write(root.join("big.jsonl"), &content).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let part = |at: u64, len: u64| content.as_bytes()[at as usize..(at + len) as usize].to_vec();

        let h = opened(&mut rig, "/big.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: 0, len: (WHOLE_READ - PAGE) as u32 }));
        rig.settle().await;
        rig.answers();
        std::fs::write(root.join("new"), content.replace('n', "m")).unwrap();
        std::fs::rename(root.join("new"), root.join("big.jsonl")).unwrap();
        rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: WHOLE_READ - PAGE, len: PAGE as u32 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == part(WHOLE_READ - PAGE, PAGE)));
        rig.ask(|id| Packet::Read(Read { id, handle: h, offset: WHOLE_READ * 2, len: 16 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == part(WHOLE_READ * 2, 16)), "the rest comes from the file it opened");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_reader_whose_path_a_request_renamed_over_or_removed_leaves_nothing_for_later_opens() {
        let (base, root, mut server) = sessions("unlinked");
        let content = numbered(300_000);
        let other = content.replace('n', "m");
        for (name, content) in [("a.jsonl", &content), ("b.jsonl", &content), ("c.jsonl", &content), ("d.jsonl", &content), ("e.jsonl", &content), ("new.jsonl", &other), ("newer.jsonl", &other)] {
            std::fs::write(root.join(name), content).unwrap();
        }
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let head = &content.as_bytes()[..WHOLE_READ as usize];

        let a = opened(&mut rig, "/a.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Rename(Rename { id, oldpath: "/new.jsonl".into(), newpath: "/a.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.ask(|id| Packet::Read(Read { id, handle: a, offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == head), "the reader still reads the file it opened");
        let now = opened(&mut rig, "/a.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: now, offset: 0, len: 16 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == other.as_bytes()[..16]), "a later open reads the file that took its place");

        let b = opened(&mut rig, "/b.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Remove(Remove { id, filename: "/b.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.ask(|id| Packet::Read(Read { id, handle: b, offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == head));
        rig.ask(|id| Packet::Open(Open { id, filename: "/b.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile, "a removed transcript is gone for later opens");

        let c = opened(&mut rig, "/c.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::MkDir(MkDir { id, path: "/elsewhere".into(), attrs: FileAttributes::empty() }));
        rig.ask(|id| Packet::Read(Read { id, handle: c, offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/c.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        assert_eq!(sent, 0, "a change elsewhere leaves what a reader fetched to later opens");
        rig.answers();

        rig.ask(|id| Packet::Open(Open { id, filename: "/d.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        rig.ask(|id| Packet::Rename(Rename { id, oldpath: "/newer.jsonl".into(), newpath: "/d.jsonl".into() }));
        rig.settle().await;
        let answers = rig.answers();
        let [Packet::Handle(d), Packet::Status(_)] = &answers[..] else { panic!("{answers:?}") };
        rig.ask(|id| Packet::Read(Read { id, handle: d.handle.clone(), offset: 0, len: WHOLE_READ as u32 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == head));
        let now = opened(&mut rig, "/d.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: now, offset: 0, len: 16 }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == other.as_bytes()[..16]), "also when the rename was asked for before the open was answered");

        let e = opened(&mut rig, "/e.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Rename(Rename { id, oldpath: "/missing.jsonl".into(), newpath: "/e.jsonl".into() }));
        rig.settle().await;
        assert_ne!(code(rig.answer()), StatusCode::Ok);
        let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: e, offset: 0, len: WHOLE_READ as u32 }));
        assert_eq!(sent as u64, 1 + FETCH_WINDOW, "a reader whose path a request touched is still fetched");
        rig.settle().await;
        rig.answers();
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/e.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        assert_eq!(sent, 1, "but what it fetched answers no later open");
        rig.settle().await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn the_loop_ends_once_sshfs_has_left_and_the_laptop_has_answered_and_not_before() {
        let (base, root, mut server) = sessions("loop");
        let warm = warm_of(&mut server);
        let Rig { mut near, client: mut answers, server: requests, conn, .. } = Rig::new(warm, true, server);
        let (from_laptop, to_laptop) = tokio::io::split(conn);
        let (client, mut from_client) = mpsc::unbounded_channel();
        let (answered, mut from_server) = mpsc::unbounded_channel();
        tokio::spawn(read_packets(from_laptop, answered));
        tokio::spawn(write_packets(to_laptop, requests, Some(near.queue.clone())));
        let raw = |packet: Packet| Bytes::try_from(packet).unwrap().slice(4..);
        let line = b"{\"n\":1}\n";

        client.send(raw(Packet::Open(Open { id: 1, filename: "/new.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }))).unwrap();
        let opened = tokio::select! {
            _ = run(&mut near, &mut from_client, &mut from_server, std::future::pending()) => panic!("the loop ended with sshfs still there"),
            () = tokio::time::sleep(DRAIN / 2) => panic!("sshfs was not answered"),
            answer = answers.recv() => handle(Packet::try_from(&mut answer.unwrap().slice(4..)).unwrap()),
        };
        client.send(raw(Packet::Open(Open { id: 2, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }))).unwrap();
        client.send(raw(Packet::Write(Write { id: 3, handle: opened.clone(), offset: 0, data: line.to_vec() }))).unwrap();
        client.send(raw(Packet::Close(Close { id: 4, handle: opened }))).unwrap();
        drop(client);
        let ended = tokio::time::timeout(DRAIN / 2, run(&mut near, &mut from_client, &mut from_server, std::future::pending())).await;
        assert!(matches!(ended, Ok(false)), "{ended:?}");
        assert!(near.idle(), "the laptop has answered everything");
        assert_eq!(std::fs::read(root.join("new.jsonl")).unwrap(), line, "a write held behind an open's fetch reached the laptop");
        assert_eq!(answers.len(), 3, "and sshfs was answered for the open, the write and the close");

        let (_client, mut from_client) = mpsc::unbounded_channel();
        let (answered, mut from_server) = mpsc::unbounded_channel();
        assert!(run(&mut near, &mut from_client, &mut from_server, std::future::ready(())).await, "a signal to stop is reported as one");
        drop(answered);
        assert!(!run(&mut near, &mut from_client, &mut from_server, std::future::pending()).await, "the laptop going away is not");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_still_held_when_the_wait_for_the_laptop_ends_is_reported() {
        for change in ["write", "cut", "remove"] {
            let (base, _root, mut server) = sessions(&format!("held-{change}"));
            let warm = warm_of(&mut server);
            let mut rig = Rig::new(warm, true, server);
            rig.settle().await;
            let own = opened(&mut rig, "/new.jsonl", APPEND).await;
            assert!(!rig.near.behind());

            rig.ask(|id| Packet::Open(Open { id, filename: "/old.jsonl".into(), pflags: APPEND, attrs: FileAttributes::empty() }));
            rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
            assert!(!rig.near.behind(), "a lookup still held is no loss");
            rig.ask(|id| match change {
                "write" => Packet::Write(Write { id, handle: own, offset: 0, data: b"{\"n\":1}\n".to_vec() }),
                "cut" => Packet::FSetStat(FSetStat { id, handle: own, attrs: FileAttributes { size: Some(0), ..FileAttributes::empty() } }),
                _ => Packet::Remove(Remove { id, filename: "/new.jsonl".into() }),
            });
            let (client, mut from_client) = mpsc::unbounded_channel();
            let (_server, mut from_server) = mpsc::unbounded_channel();
            drop(client);
            assert!(!run(&mut rig.near, &mut from_client, &mut from_server, std::future::pending()).await);
            assert!(rig.near.behind(), "{change}: a change the laptop never got counts as one that may not have reached it");
            std::fs::remove_dir_all(base).unwrap();
        }
    }

    #[tokio::test]
    async fn a_change_the_laptop_refuses_drops_the_copy() {
        let (base, root, mut server) = sessions("unsaved");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let line = b"{\"n\":1}\n";

        let w = opened(&mut rig, "/new.jsonl", APPEND).await;
        rig.ask(|id| Packet::Write(Write { id, handle: w.clone(), offset: 0, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        let sent = rig.server.try_recv().unwrap();
        let refusal = Bytes::try_from(Packet::error(u32::from_be_bytes(sent[5..9].try_into().unwrap()), StatusCode::Failure)).unwrap();
        rig.near.from_server(refusal.slice(4..));
        assert!(rig.near.warning.is_some(), "claudette says the transcript could not be saved");
        rig.ask(|id| Packet::Write(Write { id, handle: w.clone(), offset: 8, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Failure, "claude's next write fails");
        rig.ask(|id| Packet::Close(Close { id, handle: w }));
        assert_eq!(code(rig.answer()), StatusCode::Failure, "and so does its close");
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/new.jsonl".into() }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(0)), "and claude is told the size the laptop has");

        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
        rig.settle().await;
        rig.answers();
        let h = opened(&mut rig, "/old.jsonl", APPEND).await;
        rig.ask(|id| Packet::Close(Close { id, handle: h }));
        rig.settle().await;
        rig.answers();
        std::fs::remove_file(root.join("old.jsonl")).unwrap();
        let now = unix_now();
        rig.ask(|id| Packet::SetStat(SetStat { id, path: "/old.jsonl".into(), attrs: FileAttributes { atime: Some(now), mtime: Some(now), ..FileAttributes::empty() } }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.settle().await;
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/old.jsonl".into() }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile, "a refused change of times does the same");
        std::fs::remove_dir_all(base).unwrap();
    }

    fn refusal(sent: &Bytes) -> Bytes {
        let id = u32::from_be_bytes(sent[5..9].try_into().unwrap());
        Bytes::try_from(Packet::error(id, StatusCode::Failure)).unwrap().slice(4..)
    }

    #[tokio::test]
    async fn a_refusal_that_comes_after_the_close_fails_every_handle_on_the_transcript() {
        let (base, _root, mut server) = sessions("late");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let line = b"{\"n\":1}\n";

        let a = opened(&mut rig, "/new.jsonl", APPEND).await;
        let b = opened(&mut rig, "/new.jsonl", APPEND).await;
        rig.ask(|id| Packet::Write(Write { id, handle: a.clone(), offset: 0, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        let write = rig.server.try_recv().unwrap();
        rig.ask(|id| Packet::Close(Close { id, handle: a }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.near.from_server(refusal(&write));
        assert!(rig.near.warning.is_some(), "claudette says the transcript could not be saved");

        let (_, sent) = rig.ask(|id| Packet::FSetStat(FSetStat { id, handle: b.clone(), attrs: FileAttributes { size: Some(0), ..FileAttributes::empty() } }));
        assert_eq!((code(rig.answer()), sent), (StatusCode::Failure, 0), "a cut through another handle fails and is not sent");
        rig.ask(|id| Packet::Write(Write { id, handle: b.clone(), offset: 0, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Failure, "and so does its write");
        rig.ask(|id| Packet::Close(Close { id, handle: b }));
        assert_eq!(code(rig.answer()), StatusCode::Failure, "and its close");
        rig.ask(|id| Packet::Lstat(Lstat { id, path: "/new.jsonl".into() }));
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(0)), "claude is told the size the laptop has");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_refusal_follows_a_transcript_renamed_since_the_write() {
        let (base, _root, mut server) = sessions("renamed");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let line = b"{\"n\":1}\n";

        let a = opened(&mut rig, "/new.jsonl", APPEND).await;
        rig.ask(|id| Packet::Write(Write { id, handle: a.clone(), offset: 0, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.settle().await;
        rig.ask(|id| Packet::Rename(Rename { id, oldpath: "/new.jsonl".into(), newpath: "/b.jsonl".into() }));
        rig.ask(|id| Packet::Write(Write { id, handle: a.clone(), offset: 8, data: line.to_vec() }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        let (rename, write) = (rig.server.try_recv().unwrap(), rig.server.try_recv().unwrap());
        rig.conn.write_all(&rename).await.unwrap();
        rig.step().await;
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.ask(|id| Packet::Close(Close { id, handle: a }));
        assert_eq!(code(rig.answer()), StatusCode::Ok);
        rig.near.from_server(refusal(&write));

        let (_, sent) = rig.ask(|id| Packet::Lstat(Lstat { id, path: "/b.jsonl".into() }));
        assert_eq!(sent, 1, "the copy under the new name is gone, so the laptop is asked");
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(8)));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn what_a_read_fetched_is_dropped_when_the_laptop_refuses_claudes_change_of_times() {
        let (base, root, mut server) = sessions("gone");
        std::fs::write(root.join("big.jsonl"), numbered(300_000)).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let r = read_from_its_start(&mut rig, "/big.jsonl").await;
        rig.ask(|id| Packet::Close(Close { id, handle: r }));
        rig.settle().await;
        rig.answers();
        std::fs::remove_file(root.join("big.jsonl")).unwrap();

        let now = unix_now();
        rig.ask(|id| Packet::SetStat(SetStat { id, path: "/big.jsonl".into(), attrs: FileAttributes { atime: Some(now), mtime: Some(now), ..FileAttributes::empty() } }));
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile);
        let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: "/big.jsonl".into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
        assert_eq!(sent, 1, "the laptop is asked");
        rig.settle().await;
        assert_eq!(code(rig.answer()), StatusCode::NoSuchFile);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn what_a_read_fetched_is_dropped_by_a_request_that_may_have_changed_the_transcript() {
        let (base, root, mut server) = sessions("dropped");
        std::fs::write(root.join("memory/big.jsonl"), numbered(300_000)).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let path = "/memory/big.jsonl";
        type Request = fn(u32) -> Packet;
        let changes: [(&str, Request); 4] = [
            ("an unknown request", |id| Packet::Extended(Extended { id, request: "unknown@claudette".into(), data: vec![] })),
            ("a folder made in its place", |id| Packet::MkDir(MkDir { id, path: "/memory/big.jsonl".into(), attrs: FileAttributes::empty() })),
            ("a new size", |id| Packet::SetStat(SetStat { id, path: "/memory/big.jsonl".into(), attrs: FileAttributes { size: Some(WHOLE_READ * 2), ..FileAttributes::empty() } })),
            ("its folder renamed", |id| Packet::Rename(Rename { id, oldpath: "/memory".into(), newpath: "/moved".into() })),
        ];
        for (name, change) in changes {
            let r = read_from_its_start(&mut rig, path).await;
            rig.ask(|id| Packet::Close(Close { id, handle: r }));
            rig.settle().await;
            rig.answers();
            let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: path.into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
            assert_eq!(sent, 0, "{name}: before it, opened from what was fetched");
            rig.ask(change);
            rig.settle().await;
            rig.answers();
            let (_, sent) = rig.ask(|id| Packet::Open(Open { id, filename: path.into(), pflags: OpenFlags::READ, attrs: FileAttributes::empty() }));
            assert_eq!(sent, 1, "{name}: after it, the laptop is asked");
            rig.settle().await;
            rig.answers();
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn what_a_read_fetched_is_never_the_copy_of_another_transcript() {
        let (base, root, mut server) = sessions("another");
        let content = numbered(300_000);
        let other = content.replace('n', "m");
        let then = SystemTime::now() - Duration::from_secs(100);
        for (name, content) in [("a.jsonl", &content), ("b.jsonl", &other)] {
            std::fs::write(root.join(name), content).unwrap();
            std::fs::File::options().write(true).open(root.join(name)).unwrap().set_modified(then).unwrap();
        }
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        read_from_its_start(&mut rig, "/a.jsonl").await;
        let b = opened(&mut rig, "/b.jsonl", APPEND).await;
        rig.ask(|id| Packet::Read(Read { id, handle: b, offset: 0, len: 16 }));
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == other.as_bytes()[..16]));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_that_grows_past_what_a_fetch_read_is_read_from_the_laptop() {
        let (base, root, mut server) = sessions("grows");
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let h = opened(&mut rig, "/old.jsonl", OpenFlags::READ).await;
        rig.ask(|id| Packet::Read(Read { id, handle: h, offset: 0, len: WHOLE_READ as u32 }));
        let mut answered = vec![];
        for _ in 0..2 {
            let request = rig.server.try_recv().unwrap();
            rig.conn.write_all(&request).await.unwrap();
            let len = rig.conn.read_u32().await.unwrap();
            let mut packet = vec![0u8; len as usize];
            rig.conn.read_exact(&mut packet).await.unwrap();
            answered.push(Bytes::from(packet));
        }
        let content = numbered(300_000);
        std::fs::write(root.join("old.jsonl"), &content).unwrap();
        for packet in answered {
            rig.near.from_server(packet);
        }
        rig.settle().await;
        assert!(matches!(rig.answer(), Packet::Data(d) if d.data == content.as_bytes()[..WHOLE_READ as usize]));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_transcript_with_only_its_end_kept_is_cut_as_the_laptop_cuts_it() {
        let (base, root, mut server) = sessions("cut");
        std::fs::File::create(root.join("past.jsonl")).unwrap().set_len(FETCH_MAX + 1).unwrap();
        let warm = warm_of(&mut server);
        let mut rig = Rig::new(warm, true, server);
        rig.settle().await;
        let line = b"{\"n\":1}\n";
        let kept_from = FETCH_MAX + 1 - KEPT_TAIL;

        let h = opened(&mut rig, "/past.jsonl", APPEND).await;
        for (by_handle, size) in [(true, kept_from + 10), (true, kept_from - 10), (false, kept_from - 20)] {
            let attrs = FileAttributes { size: Some(size), ..FileAttributes::empty() };
            if by_handle {
                rig.ask(|id| Packet::FSetStat(FSetStat { id, handle: h.clone(), attrs }));
            } else {
                rig.ask(|id| Packet::SetStat(SetStat { id, path: "/past.jsonl".into(), attrs }));
            }
            assert_eq!(code(rig.answer()), StatusCode::Ok);
            rig.ask(|id| Packet::Write(Write { id, handle: h.clone(), offset: size, data: line.to_vec() }));
            assert_eq!(code(rig.answer()), StatusCode::Ok);
            rig.settle().await;
            let laptop = std::fs::read(root.join("past.jsonl")).unwrap();
            assert_eq!((laptop.len() as u64, &laptop[size as usize..]), (size + line.len() as u64, &line[..]), "cut to {size}, then appended to");
            rig.ask(|id| Packet::Lstat(Lstat { id, path: "/past.jsonl".into() }));
            assert!(matches!(rig.answer(), Packet::Attrs(a) if a.attrs.size == Some(laptop.len() as u64)), "claude is told the size the laptop has");
            let (_, sent) = rig.ask(|id| Packet::Read(Read { id, handle: h.clone(), offset: size, len: 64 }));
            assert!(matches!(rig.answer(), Packet::Data(d) if d.data == line));
            assert_eq!(sent, 0, "and reads the end here");
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}

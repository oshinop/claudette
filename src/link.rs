use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

pub const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 16 << 20;
const MAX_UNACKED: usize = 64 << 20;

pub const STDIO: u32 = 0;
pub const STDERR: u32 = 1;

pub const READY: &str = "claudette helper ready";
pub const MISSING: &str = "claudette helper missing";
pub const GONE: &str = "claudette helper gone";

#[derive(Debug, Clone, PartialEq)]
pub struct Start {
    pub command: String,
    pub sockets: Vec<String>,
    pub pty: Option<(u16, u16)>,
    pub env: Map<String, Value>,
    pub detach_timeout: u64,
}

impl Start {
    pub fn to_json(&self) -> Value {
        json!({
            "command": self.command,
            "sockets": self.sockets,
            "pty": self.pty.map(|(rows, cols)| json!({ "rows": rows, "cols": cols })),
            "env": self.env,
            "detachTimeout": self.detach_timeout,
        })
    }

    pub fn from_json(v: &Value) -> Option<Start> {
        Some(Start {
            command: v.get("command")?.as_str()?.to_owned(),
            sockets: v.get("sockets")?.as_array()?.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
            pty: v.get("pty").filter(|p| !p.is_null()).and_then(|p| Some((p.get("rows")?.as_u64()? as u16, p.get("cols")?.as_u64()? as u16))),
            env: v.get("env").and_then(Value::as_object).cloned().unwrap_or_default(),
            detach_timeout: v.get("detachTimeout").and_then(Value::as_u64).unwrap_or(12 * 3600),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Hello(Value),
    Start(Value),
    File { name: String, data: Vec<u8> },
    Data(u32, Vec<u8>),
    Open { chan: u32, index: u32 },
    Close(u32),
    Resize { rows: u16, cols: u16 },
    Signal(i32),
    Exit(i32),
    Bye,
    Ack(u64),
    Deliver(Vec<u8>),
    Notice(String),
    Continue,
}

impl Frame {
    fn kind(&self) -> u8 {
        match self {
            Frame::Hello(_) => 1,
            Frame::Start(_) => 2,
            Frame::File { .. } => 13,
            Frame::Data(..) => 3,
            Frame::Open { .. } => 4,
            Frame::Close(_) => 5,
            Frame::Resize { .. } => 6,
            Frame::Signal(_) => 7,
            Frame::Exit(_) => 8,
            Frame::Bye => 9,
            Frame::Ack(_) => 10,
            Frame::Deliver(_) => 11,
            Frame::Continue => 14,
            Frame::Notice(_) => 12,
        }
    }

    fn body(&self) -> Vec<u8> {
        match self {
            Frame::Hello(v) | Frame::Start(v) => v.to_string().into_bytes(),
            Frame::File { name, data } => [&(name.len() as u32).to_be_bytes()[..], name.as_bytes(), data].concat(),
            Frame::Data(chan, data) => [&chan.to_be_bytes()[..], data].concat(),
            Frame::Open { chan, index } => [chan.to_be_bytes(), index.to_be_bytes()].concat(),
            Frame::Close(chan) => chan.to_be_bytes().to_vec(),
            Frame::Resize { rows, cols } => [rows.to_be_bytes(), cols.to_be_bytes()].concat(),
            Frame::Signal(n) | Frame::Exit(n) => n.to_be_bytes().to_vec(),
            Frame::Bye | Frame::Continue => vec![],
            Frame::Ack(seq) => seq.to_be_bytes().to_vec(),
            Frame::Deliver(line) => line.clone(),
            Frame::Notice(text) => text.as_bytes().to_vec(),
        }
    }

    fn parse(kind: u8, body: &[u8]) -> std::io::Result<Frame> {
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad frame of kind {kind}"));
        let u32_at = |at: usize| body.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().expect("4 bytes"))).ok_or_else(bad);
        Ok(match kind {
            1 | 2 => {
                let v: Value = serde_json::from_slice(body).map_err(|_| bad())?;
                if kind == 1 { Frame::Hello(v) } else { Frame::Start(v) }
            }
            3 => Frame::Data(u32_at(0)?, body[4..].to_vec()),
            4 => Frame::Open { chan: u32_at(0)?, index: u32_at(4)? },
            5 => Frame::Close(u32_at(0)?),
            6 => {
                let v = u32_at(0)?;
                Frame::Resize { rows: (v >> 16) as u16, cols: (v & 0xffff) as u16 }
            }
            7 => Frame::Signal(u32_at(0)? as i32),
            8 => Frame::Exit(u32_at(0)? as i32),
            9 => Frame::Bye,
            14 => Frame::Continue,
            10 => Frame::Ack(body.get(..8).map(|b| u64::from_be_bytes(b.try_into().expect("8 bytes"))).ok_or_else(bad)?),
            11 => Frame::Deliver(body.to_vec()),
            12 => Frame::Notice(String::from_utf8_lossy(body).into_owned()),
            13 => {
                let len = u32_at(0)? as usize;
                let end = 4usize.checked_add(len).ok_or_else(bad)?;
                let name = body.get(4..end).ok_or_else(bad).and_then(|b| String::from_utf8(b.to_vec()).map_err(|_| bad()))?;
                Frame::File { name, data: body.get(end..).ok_or_else(bad)?.to_vec() }
            }
            _ => return Err(bad()),
        })
    }

    pub fn encode(&self, seq: u64) -> Vec<u8> {
        let body = self.body();
        let len = (8 + 1 + body.len()) as u32;
        let mut out = Vec::with_capacity(4 + len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&seq.to_be_bytes());
        out.push(self.kind());
        out.extend_from_slice(&body);
        out
    }
}

pub async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> std::io::Result<(u64, Frame)> {
    let len = reader.read_u32().await? as usize;
    if !(9..=MAX_FRAME).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let seq = u64::from_be_bytes(buf[..8].try_into().expect("8 bytes"));
    Ok((seq, Frame::parse(buf[8], &buf[9..])?))
}

type Writer = Box<dyn AsyncWrite + Unpin + Send>;

struct Conn {
    frames: mpsc::UnboundedSender<Bytes>,
    _writer: AbortOnDropHandle<()>,
}

async fn write_frames(mut writer: Writer, mut frames: mpsc::UnboundedReceiver<Bytes>) {
    while let Some(bytes) = frames.recv().await {
        if writer.write_all(&bytes).await.is_err() || (frames.is_empty() && writer.flush().await.is_err()) {
            return;
        }
    }
}

struct Out {
    conn: Option<Conn>,
    next: u64,
    unacked: VecDeque<(u64, Bytes)>,
    bytes: usize,
}

impl Out {
    fn write(&self, bytes: Bytes) {
        if let Some(conn) = &self.conn {
            let _ = conn.frames.send(bytes);
        }
    }
}

pub struct Link {
    out: Mutex<Out>,
    room: tokio::sync::watch::Sender<u64>,
    received: AtomicU64,
    acked: AtomicU64,
}

impl Default for Link {
    fn default() -> Self {
        Link {
            out: Mutex::new(Out { conn: None, next: 1, unacked: VecDeque::new(), bytes: 0 }),
            room: tokio::sync::watch::channel(0).0,
            received: AtomicU64::new(0),
            acked: AtomicU64::new(0),
        }
    }
}

impl Link {
    pub async fn send(&self, frame: &Frame) {
        let mut room = self.room.subscribe();
        loop {
            {
                let mut out = self.out.lock().unwrap();
                if out.bytes <= MAX_UNACKED {
                    let seq = out.next;
                    out.next += 1;
                    let bytes = Bytes::from(frame.encode(seq));
                    out.bytes += bytes.len();
                    out.write(bytes.clone());
                    out.unacked.push_back((seq, bytes));
                    return;
                }
            }
            if room.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn send_now(&self, frame: &Frame) {
        self.out.lock().unwrap().write(Bytes::from(frame.encode(0)));
    }

    pub fn acknowledged(&self, upto: u64) {
        let mut out = self.out.lock().unwrap();
        while out.unacked.front().is_some_and(|(seq, _)| *seq <= upto) {
            let (_, bytes) = out.unacked.pop_front().expect("checked");
            out.bytes -= bytes.len();
        }
        drop(out);
        self.room.send_replace(upto);
    }

    pub fn attach(&self, writer: Writer, peer_received: u64) {
        self.acknowledged(peer_received);
        let (frames, queue) = mpsc::unbounded_channel();
        let mut out = self.out.lock().unwrap();
        for (_, bytes) in &out.unacked {
            let _ = frames.send(bytes.clone());
        }
        out.conn = Some(Conn { frames, _writer: AbortOnDropHandle::new(tokio::spawn(write_frames(writer, queue))) });
    }

    pub fn detach(&self) {
        self.out.lock().unwrap().conn = None;
    }

    pub fn attached(&self) -> bool {
        self.out.lock().unwrap().conn.is_some()
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::SeqCst)
    }

    pub fn accept(&self, seq: u64) -> std::io::Result<bool> {
        let last = self.received.load(Ordering::SeqCst);
        if seq <= last {
            return Ok(false);
        }
        if seq != last + 1 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("frame {seq} after {last}")));
        }
        self.received.store(seq, Ordering::SeqCst);
        Ok(true)
    }

    pub fn ack(&self) {
        let received = self.received();
        if received > self.acked.swap(received, Ordering::SeqCst) {
            self.send_now(&Frame::Ack(received));
        }
    }

    pub async fn receive<R, F, Fut>(&self, mut reader: R, mut handle: F) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin,
        F: FnMut(Frame) -> Fut,
        Fut: Future<Output = ()>,
    {
        let reading = async {
            let mut since = 0u32;
            loop {
                let (seq, frame) = match read_frame(&mut reader).await {
                    Ok(read) => read,
                    Err(e) => return Err::<(), std::io::Error>(e),
                };
                match frame {
                    Frame::Ack(upto) => self.acknowledged(upto),
                    Frame::Hello(_) => {}
                    frame if seq != 0 => {
                        if self.accept(seq)? {
                            handle(frame).await;
                            since += 1;
                            if since >= 64 {
                                since = 0;
                                self.ack();
                            }
                        }
                    }
                    frame => handle(frame).await,
                }
            }
        };
        let ticking = async {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
            loop {
                tick.tick().await;
                self.ack();
            }
        };
        tokio::select! {
            result = reading => result,
            () = ticking => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_round_trips() {
        let start = Start { command: "echo hi".into(), sockets: vec!["/tmp/a.sock".into()], pty: Some((40, 120)), env: Map::new(), detach_timeout: 60 };
        assert_eq!(Start::from_json(&start.to_json()), Some(start));
    }

    #[test]
    fn every_frame_round_trips() {
        let frames = [
            Frame::Hello(json!({ "protocol": 1 })),
            Frame::Start(json!({ "command": "x" })),
            Frame::File { name: "mcp.json".into(), data: b"{}".to_vec() },
            Frame::Data(7, b"bytes".to_vec()),
            Frame::Open { chan: 3, index: 9 },
            Frame::Close(4),
            Frame::Resize { rows: 40, cols: 120 },
            Frame::Signal(15),
            Frame::Continue,
            Frame::Exit(-1),
            Frame::Bye,
            Frame::Ack(1 << 40),
            Frame::Deliver(b"{}".to_vec()),
            Frame::Notice("hi".into()),
        ];
        for frame in frames {
            let bytes = frame.encode(5);
            let (seq, back) = futures_util::FutureExt::now_or_never(read_frame(&mut &bytes[..])).unwrap().unwrap();
            assert_eq!((seq, back), (5, frame));
        }
    }

    #[tokio::test]
    async fn after_a_reconnect_only_the_unacknowledged_frames_go_again_in_order() {
        let link = Link::default();
        for n in 0..3u32 {
            link.send(&Frame::Data(0, vec![n as u8])).await;
        }
        let (mut a, b) = tokio::io::duplex(1 << 16);
        link.attach(Box::new(b), 1);
        link.send(&Frame::Data(0, vec![3])).await;
        let mut got = vec![];
        for _ in 0..3 {
            let (seq, frame) = read_frame(&mut a).await.unwrap();
            got.push((seq, frame));
        }
        assert_eq!(got, [(2, Frame::Data(0, vec![1])), (3, Frame::Data(0, vec![2])), (4, Frame::Data(0, vec![3]))]);
    }

    #[tokio::test]
    async fn a_reconnect_goes_through_while_the_old_connection_is_stuck_and_every_unacknowledged_frame_arrives_once_in_order() {
        let link = Link::default();
        let (mut stuck, old) = tokio::io::duplex(64);
        link.attach(Box::new(old), 0);
        for n in 0..3u8 {
            link.send(&Frame::Data(0, vec![n; 1024])).await;
        }
        tokio::task::yield_now().await;
        let (mut next, new) = tokio::io::duplex(1 << 16);
        link.attach(Box::new(new), 1);
        link.send(&Frame::Data(0, vec![3; 1024])).await;
        let mut abandoned = vec![];
        stuck.read_to_end(&mut abandoned).await.unwrap();
        assert!(abandoned.len() <= 64);
        link.send(&Frame::Data(0, vec![4; 1024])).await;
        let mut got = vec![];
        for _ in 0..4 {
            got.push(read_frame(&mut next).await.unwrap());
        }
        assert_eq!(got, (2..=5u8).map(|n| (u64::from(n), Frame::Data(0, vec![n - 1; 1024]))).collect::<Vec<_>>());
    }

    #[test]
    fn duplicates_are_dropped_and_gaps_refused() {
        let link = Link::default();
        assert!(link.accept(1).unwrap());
        assert!(!link.accept(1).unwrap());
        assert!(link.accept(2).unwrap());
        assert!(link.accept(4).is_err());
    }
}

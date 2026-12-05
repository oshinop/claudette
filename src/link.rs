use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 16 << 20;
const MAX_UNACKED: usize = 64 << 20;
pub const STALLED_WRITE: std::time::Duration = std::time::Duration::from_secs(60);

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
            Frame::Bye => vec![],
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

async fn write_out(writer: &mut Writer, bytes: &[u8]) -> std::io::Result<()> {
    let stalled = || std::io::Error::new(std::io::ErrorKind::TimedOut, "the other machine stopped taking frames");
    let mut sent = 0;
    while sent < bytes.len() {
        match tokio::time::timeout(STALLED_WRITE, writer.write(&bytes[sent..])).await {
            Ok(Ok(0)) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(Ok(n)) => sent += n,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(stalled()),
        }
    }
    tokio::time::timeout(STALLED_WRITE, writer.flush()).await.map_err(|_| stalled())?
}

struct Out {
    writer: Option<Writer>,
    next: u64,
    unacked: VecDeque<(u64, Vec<u8>)>,
    bytes: usize,
}

pub struct Link {
    out: tokio::sync::Mutex<Out>,
    room: tokio::sync::watch::Sender<u64>,
    lost: tokio::sync::Notify,
    received: AtomicU64,
    acked: AtomicU64,
}

impl Default for Link {
    fn default() -> Self {
        Link {
            out: tokio::sync::Mutex::new(Out { writer: None, next: 1, unacked: VecDeque::new(), bytes: 0 }),
            room: tokio::sync::watch::channel(0).0,
            lost: tokio::sync::Notify::new(),
            received: AtomicU64::new(0),
            acked: AtomicU64::new(0),
        }
    }
}

impl Link {
    pub async fn send(&self, frame: &Frame) {
        let mut room = self.room.subscribe();
        loop {
            let mut out = self.out.lock().await;
            if out.bytes > MAX_UNACKED {
                drop(out);
                if room.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let seq = out.next;
            out.next += 1;
            let bytes = frame.encode(seq);
            out.bytes += bytes.len();
            if let Some(writer) = out.writer.as_mut()
                && write_out(writer, &bytes).await.is_err()
            {
                out.writer = None;
                self.lost.notify_waiters();
            }
            out.unacked.push_back((seq, bytes));
            return;
        }
    }

    pub async fn send_now(&self, frame: &Frame) {
        let mut out = self.out.lock().await;
        if let Some(writer) = out.writer.as_mut()
            && write_out(writer, &frame.encode(0)).await.is_err()
        {
            out.writer = None;
            self.lost.notify_waiters();
        }
    }

    pub async fn acknowledged(&self, upto: u64) {
        let mut out = self.out.lock().await;
        while out.unacked.front().is_some_and(|(seq, _)| *seq <= upto) {
            let (_, bytes) = out.unacked.pop_front().expect("checked");
            out.bytes -= bytes.len();
        }
        drop(out);
        self.room.send_replace(upto);
    }

    pub async fn attach(&self, mut writer: Writer, peer_received: u64) -> std::io::Result<()> {
        self.acknowledged(peer_received).await;
        let mut out = self.out.lock().await;
        for (_, bytes) in &out.unacked {
            write_out(&mut writer, bytes).await?;
        }
        write_out(&mut writer, &[]).await?;
        out.writer = Some(writer);
        Ok(())
    }

    pub async fn detach(&self) {
        self.out.lock().await.writer = None;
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

    pub async fn ack(&self) {
        let received = self.received();
        if received > self.acked.swap(received, Ordering::SeqCst) {
            self.send_now(&Frame::Ack(received)).await;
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
                    Frame::Ack(upto) => self.acknowledged(upto).await,
                    Frame::Hello(_) => {}
                    frame if seq != 0 => {
                        if self.accept(seq)? {
                            handle(frame).await;
                            since += 1;
                            if since >= 64 {
                                since = 0;
                                self.ack().await;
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
                self.ack().await;
            }
        };
        tokio::select! {
            result = reading => result,
            () = ticking => Ok(()),
            () = self.lost.notified() => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the connection stopped taking frames")),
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
        link.attach(Box::new(b), 1).await.unwrap();
        link.send(&Frame::Data(0, vec![3])).await;
        let mut got = vec![];
        for _ in 0..3 {
            let (seq, frame) = read_frame(&mut a).await.unwrap();
            got.push((seq, frame));
        }
        assert_eq!(got, [(2, Frame::Data(0, vec![1])), (3, Frame::Data(0, vec![2])), (4, Frame::Data(0, vec![3]))]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_stops_taking_frames_is_dropped_at_the_stall_limit_and_its_frames_go_again_on_the_next() {
        let link = std::sync::Arc::new(Link::default());
        let (_stuck, writer) = tokio::io::duplex(64);
        link.attach(Box::new(writer), 0).await.unwrap();
        let (_peer, reader) = tokio::io::duplex(64);
        let receiving = tokio::spawn({
            let link = link.clone();
            async move { link.receive(reader, |_| async {}).await }
        });
        let sending = tokio::spawn({
            let link = link.clone();
            async move { link.send(&Frame::Data(2, vec![7; 1024])).await }
        });
        tokio::time::sleep(STALLED_WRITE - std::time::Duration::from_millis(1)).await;
        assert!(!sending.is_finished() && !receiving.is_finished());
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        sending.await.unwrap();
        assert_eq!(receiving.await.unwrap().unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
        let (mut next, writer) = tokio::io::duplex(1 << 16);
        link.attach(Box::new(writer), 0).await.unwrap();
        assert_eq!(read_frame(&mut next).await.unwrap(), (1, Frame::Data(2, vec![7; 1024])));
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

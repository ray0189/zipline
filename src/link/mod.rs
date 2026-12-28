//! The Zipline protocol: file transfer between two computers that both run Zipline.
//!
//! * Any number of TCP connections share one session, so files and parts travel side by side.
//! * Every connection is encrypted and authenticated with the Noise protocol
//!   (`NNpsk0`, X25519, AES-256-GCM, SHA-256). Both sides prove that they know the pairing code.
//! * On top runs a simple exchange: the client sends a [`Request`], the server a [`Reply`].
//!   File contents follow as raw blocks.
//! * Computers that share a folder can be found in the local network, see [`discover`].
//! * Contents are compressed when that is quicker than sending them as they are.
//! * Many small files travel in one request, large files in parts that survive a lost connection.

pub mod discover;
pub mod server;

use crate::backend::{Entry, err};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub const PORT: u16 = 47800;
const VERSION: u8 = 2;
const MAGIC: &[u8; 7] = b"ZIPLINE";
const PATTERN: &str = "Noise_NNpsk0_25519_AESGCM_SHA256";
/// Largest encrypted message of the Noise protocol, and the contents that fit in it.
const FRAME: usize = 65535;
const PLAIN: usize = FRAME - 16;
/// Encrypted data is collected up to this size before it goes to the network.
const SEND: usize = 512 << 10;
/// Block size of file contents.
pub const BLOCK: usize = 1 << 20;
/// Upper limits for one bundle of small files.
pub const BUNDLE_BYTES: u64 = 4 << 20;
pub const BUNDLE_FILES: usize = 256;
/// Error message for uploads that the server no longer knows.
pub(crate) const NO_UPLOAD: &str = "The upload was interrupted";
/// Largest message a client may send, and the largest answer (the listing of a huge folder).
const MAX_REQUEST: usize = 8 << 20;
const MAX_REPLY: usize = 256 << 20;
/// Both handshake messages are a public key and a checksum.
const HANDSHAKE: usize = 48;

/// How the error message for a wrong code starts.
pub const WRONG_CODE: &str = "The code is wrong";

/// Letters and digits that cannot be confused with each other.
const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const CODE_LEN: usize = 20;

/// A new pairing code with 100 random bits, too many to guess even with a recording of the traffic.
pub fn new_code() -> String {
    let mut raw = [0u8; CODE_LEN];
    getrandom::fill(&mut raw).expect("the system provides random numbers");
    let c: Vec<u8> = raw.iter().map(|b| ALPHABET[(b % 32) as usize]).collect();
    c.chunks(5).map(|g| std::str::from_utf8(g).unwrap()).collect::<Vec<_>>().join("-")
}

/// The encryption key that belongs to a code. Case, spaces and dashes do not matter.
pub(crate) fn key(code: &str) -> Result<[u8; 32]> {
    let c: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect();
    if c.len() != CODE_LEN || !c.bytes().all(|b| ALPHABET.contains(&b)) {
        return Err(err(ErrorKind::InvalidInput, "This is not a complete code. It has four groups of five letters and digits"));
    }
    Ok(blake3::derive_key("Zipline link v1 pairing code", c.as_bytes()))
}

pub fn valid_code(code: &str) -> bool {
    key(code).is_ok()
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub(crate) struct NewFile {
    pub path: String,
    pub size: u64,
    pub mtime: Option<i64>,
    pub mode: Option<u32>,
    /// The size is not known before the end. `size` is 0.
    pub unknown: bool,
    /// Something may be there already and is to be replaced.
    pub replace: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Request {
    Hello { session: String },
    List(String),
    /// One file as it is now. Answered with `Entries`.
    Stat(String),
    Mkdir(String),
    RemoveFile(String),
    RemoveDir(String),
    /// Answered with `Done` and the contents as blocks.
    Read { path: String, offset: u64, len: u64 },
    /// BLAKE3 of a part of a file, computed where the file is.
    Hash { path: String, offset: u64, len: u64 },
    /// Many small files at once: answered with `Files`, then the contents of all that could be read.
    Get(Vec<String>),
    /// Many small files at once: the contents follow the request, one after another.
    Put { files: Vec<NewFile>, check: bool },
    /// Start or resume an upload. Answered with `Upload`.
    Begin { file: NewFile, parts: usize },
    /// Is this part there from an earlier attempt? Answered with `Part`.
    Have { upload: u64, index: usize, offset: u64, len: u64 },
    /// The contents follow as blocks.
    Part { upload: u64, index: usize, offset: u64, len: u64 },
    Finish(u64),
    /// Throw the parts away, or keep them for later.
    Stop { upload: u64, keep: bool },
    Rename { from: String, to: String },
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Reply {
    Done,
    Error { kind: String, message: String },
    Hello { name: String, windows: bool },
    Entries(Vec<Entry>),
    Hash(String),
    Files(Vec<Result<u64, String>>),
    Stored(Vec<Option<String>>),
    Upload(u64),
    Part(Option<String>),
}

const KINDS: [(&str, ErrorKind); 9] = [
    ("not_found", ErrorKind::NotFound),
    ("denied", ErrorKind::PermissionDenied),
    ("exists", ErrorKind::AlreadyExists),
    ("full", ErrorKind::StorageFull),
    ("invalid", ErrorKind::InvalidInput),
    ("data", ErrorKind::InvalidData),
    ("unsupported", ErrorKind::Unsupported),
    ("busy", ErrorKind::ResourceBusy),
    ("other", ErrorKind::Other),
];

impl Reply {
    fn error(e: &anyhow::Error) -> Self {
        let kind = e.chain().find_map(|c| c.downcast_ref::<io::Error>()).map(|e| e.kind());
        let kind = KINDS.iter().find(|(_, k)| Some(*k) == kind).map_or("other", |(n, _)| n);
        Reply::Error { kind: kind.into(), message: format!("{e:#}") }
    }

    pub fn ok(self) -> Result<Reply> {
        match self {
            Reply::Error { kind, message } => Err(err(KINDS.iter().find(|(n, _)| *n == kind).map_or(ErrorKind::Other, |(_, k)| *k), message)),
            r => Ok(r),
        }
    }
}

/// One encrypted connection.
pub(crate) struct Wire {
    tcp: BufReader<TcpStream>,
    noise: snow::TransportState,
    frame: Vec<u8>,
    /// Decrypted, not yet read.
    plain: Vec<u8>,
    at: usize,
    /// Waiting to be encrypted.
    text: Vec<u8>,
    /// Encrypted, waiting to be sent.
    sealed: Vec<u8>,
    pace: Pace,
}

fn read_handshake(r: &mut impl Read) -> io::Result<[u8; HANDSHAKE]> {
    let mut b = [0; HANDSHAKE + 2];
    r.read_exact(&mut b)?;
    if b[..2] != (HANDSHAKE as u16).to_be_bytes() {
        return Err(io::Error::new(ErrorKind::InvalidData, "Not a Zipline handshake"));
    }
    Ok(b[2..].try_into().unwrap())
}

fn read_frame(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<()> {
    let mut len = [0; 2];
    r.read_exact(&mut len)?;
    buf.resize(u16::from_be_bytes(len) as usize, 0);
    r.read_exact(buf)
}

fn write_frame(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    w.write_all(&[&(data.len() as u16).to_be_bytes(), data].concat())
}

fn prologue() -> [u8; 8] {
    let mut p = [VERSION; 8];
    p[..7].copy_from_slice(MAGIC);
    p
}

/// Both sides first say which version they speak. It is part of the handshake, so nobody in between
/// can change it.
fn greet(tcp: &mut TcpStream) -> Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(60)))?;
    tcp.write_all(&prologue())?;
    let mut theirs = [0; 8];
    tcp.read_exact(&mut theirs)?;
    if &theirs[..7] != MAGIC {
        return Err(err(ErrorKind::InvalidData, "This is not a Zipline computer"));
    }
    if theirs[7] != VERSION {
        return Err(err(ErrorKind::Unsupported, "The two computers run different versions of Zipline. Update both"));
    }
    Ok(())
}

impl Wire {
    fn builder<'a>(key: &'a [u8; 32], prologue: &'a [u8]) -> Result<snow::Builder<'a>> {
        Ok(snow::Builder::new(PATTERN.parse()?).prologue(prologue)?.psk(0, key)?)
    }

    fn new(tcp: TcpStream, noise: snow::HandshakeState) -> Result<Self> {
        Ok(Self {
            tcp: BufReader::with_capacity(SEND, tcp),
            noise: noise.into_transport_mode()?,
            frame: Vec::with_capacity(FRAME),
            plain: vec![],
            at: 0,
            text: Vec::with_capacity(PLAIN),
            sealed: Vec::with_capacity(SEND + FRAME + 2),
            pace: Pace::default(),
        })
    }

    pub fn connect(mut tcp: TcpStream, key: &[u8; 32]) -> Result<Self> {
        greet(&mut tcp)?;
        let p = prologue();
        let mut noise = Self::builder(key, &p)?.build_initiator()?;
        let mut buf = vec![0; 1024];
        let n = noise.write_message(&[], &mut buf)?;
        write_frame(&mut tcp, &buf[..n])?;
        let denied = || err(ErrorKind::PermissionDenied, format!("{WRONG_CODE}. Compare it with the one shown on the other computer"));
        let frame = match read_handshake(&mut tcp) {
            Ok(f) => f,
            // The other side hangs up when the first message was made with a different code.
            Err(e) if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => return Err(denied()),
            Err(e) => return Err(e.into()),
        };
        noise.read_message(&frame, &mut buf).map_err(|_| denied())?;
        Self::new(tcp, noise)
    }

    fn accept(mut tcp: TcpStream, key: &[u8; 32]) -> Result<Self> {
        greet(&mut tcp)?;
        let p = prologue();
        let mut noise = Self::builder(key, &p)?.build_responder()?;
        let mut buf = [0; 1024];
        noise.read_message(&read_handshake(&mut tcp)?, &mut buf)?;
        let n = noise.write_message(&[], &mut buf)?;
        write_frame(&mut tcp, &buf[..n])?;
        Self::new(tcp, noise)
    }

    pub fn set_timeout(&self, t: Duration) -> io::Result<()> {
        self.tcp.get_ref().set_read_timeout(Some(t))
    }

    fn seal(&mut self, text: &[u8]) -> io::Result<()> {
        let at = self.sealed.len();
        self.sealed.resize(at + 2 + text.len() + 16, 0);
        let n = self.noise.write_message(text, &mut self.sealed[at + 2..]).map_err(io::Error::other)?;
        self.sealed[at..at + 2].copy_from_slice(&(n as u16).to_be_bytes());
        if self.sealed.len() >= SEND { self.send() } else { Ok(()) }
    }

    fn send(&mut self) -> io::Result<()> {
        let start = Instant::now();
        self.tcp.get_mut().write_all(&self.sealed)?;
        self.pace.sent(self.sealed.len(), start.elapsed());
        self.sealed.clear();
        Ok(())
    }

    /// Send a message. `flush` afterwards.
    pub fn put(&mut self, m: &impl Serialize) -> Result<()> {
        let b = serde_json::to_vec(m)?;
        self.write_all(&(b.len() as u32).to_le_bytes())?;
        Ok(self.write_all(&b)?)
    }

    pub fn get<T: DeserializeOwned>(&mut self, limit: usize) -> Result<T> {
        let n = self.number()? as usize;
        if n > limit {
            return Err(err(ErrorKind::InvalidData, "The other side sent something unexpected"));
        }
        let mut b = vec![];
        // Grows with what really arrives, not with what was announced.
        Read::by_ref(self).take(n as u64).read_to_end(&mut b)?;
        Ok(serde_json::from_slice(&b)?)
    }

    fn number(&mut self) -> io::Result<u32> {
        let mut b = [0; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn put_block(&mut self, data: &[u8]) -> io::Result<()> {
        let pressed = self.pace.press(data);
        let r = match &pressed {
            Some(p) => self.write_all(&(p.len() as u32 | PRESSED).to_le_bytes()).and_then(|_| self.write_all(p)),
            None => self.write_all(&(data.len() as u32).to_le_bytes()).and_then(|_| self.write_all(data)),
        };
        self.pace.spare = pressed.unwrap_or_default();
        r
    }

    /// Send everything from `src` as blocks. An error of `src` is passed on to the other side and
    /// returned as the inner result; the connection stays usable.
    pub fn put_blocks(&mut self, src: &mut dyn Read) -> Result<Result<()>> {
        let mut buf = vec![0; BLOCK];
        loop {
            match src.read(&mut buf) {
                Ok(0) => {
                    self.write_all(&0u32.to_le_bytes())?;
                    return Ok(Ok(()));
                }
                Ok(n) => {
                    self.put_block(&buf[..n])?;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    let e = anyhow::Error::from(e);
                    self.write_all(&FAILED.to_le_bytes())?;
                    self.put(&Reply::error(&e))?;
                    return Ok(Err(e));
                }
            }
        }
    }
}

/// Block length that says "an error message follows instead".
const FAILED: u32 = u32::MAX;
/// Bit in the block length that says "compressed".
const PRESSED: u32 = 1 << 30;

/// Decides for one connection whether compressing pays off, by measuring both ways.
#[derive(Default)]
struct Pace {
    /// Seconds the network takes per byte. Close to zero while it accepts everything at once.
    network: f64,
    /// Seconds compressing takes per byte, and what is left of each byte. Both from the last try.
    work: f64,
    ratio: f64,
    blocks: u32,
    /// Kept to avoid allocating.
    spare: Vec<u8>,
}

impl Pace {
    /// The contents can change in the middle of a file, so try again after this many blocks.
    const TRY_EVERY: u32 = 16;

    fn sent(&mut self, bytes: usize, time: Duration) {
        // Small messages say little about the speed.
        if bytes >= SEND / 4 {
            self.network += (time.as_secs_f64() / bytes as f64 - self.network) * 0.2;
        }
    }

    fn pays_off(&self) -> bool {
        self.work + self.ratio * self.network < self.network * 0.95
    }

    /// The compressed block, if it should be sent instead.
    fn press(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let test = self.blocks.is_multiple_of(Self::TRY_EVERY);
        self.blocks = self.blocks.wrapping_add(1);
        if data.len() < 512 || !test && !self.pays_off() {
            return None;
        }
        let start = Instant::now();
        let mut out = std::mem::take(&mut self.spare);
        out.resize(lz4_flex::block::get_maximum_output_size(data.len()), 0);
        let n = lz4_flex::block::compress_into(data, &mut out).unwrap_or(data.len());
        out.truncate(n);
        self.work = start.elapsed().as_secs_f64() / data.len() as f64;
        self.ratio = n as f64 / data.len() as f64;
        if n < data.len() && self.pays_off() {
            return Some(out);
        }
        self.spare = out;
        None
    }
}

impl Read for Wire {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.at == self.plain.len() {
            read_frame(&mut self.tcp, &mut self.frame)?;
            let broken = |_| io::Error::new(ErrorKind::ConnectionAborted, "The connection was tampered with or damaged");
            // Straight into the caller's buffer if everything fits.
            if out.len() >= self.frame.len() {
                match self.noise.read_message(&self.frame, out).map_err(broken)? {
                    0 => continue,
                    n => return Ok(n),
                }
            }
            self.plain.resize(self.frame.len(), 0);
            let n = self.noise.read_message(&self.frame, &mut self.plain).map_err(broken)?;
            self.plain.truncate(n);
            self.at = 0;
        }
        let n = out.len().min(self.plain.len() - self.at);
        out[..n].copy_from_slice(&self.plain[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Write for Wire {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.text.is_empty() && data.len() >= PLAIN {
            self.seal(&data[..PLAIN])?;
            return Ok(PLAIN);
        }
        let n = data.len().min(PLAIN - self.text.len());
        self.text.extend_from_slice(&data[..n]);
        if self.text.len() == PLAIN {
            self.push_text()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.push_text()?;
        self.send()
    }
}

impl Wire {
    pub fn reply(&mut self) -> Result<Reply> {
        self.get(MAX_REPLY)
    }

    fn push_text(&mut self) -> io::Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        let text = std::mem::take(&mut self.text);
        let r = self.seal(&text);
        self.text = text;
        self.text.clear();
        r
    }
}

impl Blocks<Wire> {
    pub fn into_wire(self) -> Wire {
        self.wire
    }
}

/// Reads the blocks that [`Wire::put_blocks`] sends.
pub(crate) struct Blocks<W: std::borrow::BorrowMut<Wire>> {
    wire: W,
    /// Left of the current block.
    left: usize,
    /// The current block if it came compressed, and how much of it has been read.
    block: Vec<u8>,
    at: usize,
    done: bool,
}

impl<W: std::borrow::BorrowMut<Wire>> Blocks<W> {
    pub fn new(wire: W) -> Self {
        Self { wire, left: 0, block: vec![], at: 0, done: false }
    }

    pub fn done(&self) -> bool {
        self.done
    }

    /// Skip whatever is left, so that the next message can be read.
    pub fn drain(&mut self) -> io::Result<()> {
        let mut buf = vec![0; 64 << 10];
        while !self.done {
            match self.read(&mut buf) {
                Err(e) if !self.done => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

impl<W: std::borrow::BorrowMut<Wire>> Read for Blocks<W> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        let w = self.wire.borrow_mut();
        if self.at == self.block.len() && self.left == 0 {
            match w.number()? {
                0 => {
                    self.done = true;
                    return Ok(0);
                }
                FAILED => {
                    let r: Result<Reply> = w.get(MAX_REQUEST);
                    let e = r.map_err(io::Error::other)?.ok().err();
                    self.done = true;
                    return Err(match e.map(|e| e.downcast::<io::Error>()) {
                        Some(Ok(e)) => e,
                        _ => io::Error::other("The other side could not read the file"),
                    });
                }
                n if n & PRESSED != 0 && (n ^ PRESSED) as usize <= BLOCK => {
                    let mut packed = vec![0; (n ^ PRESSED) as usize];
                    w.read_exact(&mut packed)?;
                    self.block.resize(BLOCK, 0);
                    self.at = 0;
                    let n = lz4_flex::block::decompress_into(&packed, &mut self.block).unwrap_or(0);
                    self.block.truncate(n);
                    if n == 0 {
                        return Err(io::Error::new(ErrorKind::InvalidData, "The other side sent something unexpected"));
                    }
                }
                n if n as usize > BLOCK => return Err(io::Error::new(ErrorKind::InvalidData, "The other side sent something unexpected")),
                n => self.left = n as usize,
            }
        }
        if self.at < self.block.len() {
            let n = out.len().min(self.block.len() - self.at);
            out[..n].copy_from_slice(&self.block[self.at..self.at + n]);
            self.at += n;
            return Ok(n);
        }
        let n = out.len().min(self.left);
        let n = w.read(&mut out[..n])?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.left -= n;
        Ok(n)
    }
}

pub(crate) fn parse_hash(h: &str) -> Result<blake3::Hash> {
    match blake3::Hash::from_hex(h) {
        Ok(h) => Ok(h),
        Err(_) => bail!("The other side sent an invalid checksum"),
    }
}

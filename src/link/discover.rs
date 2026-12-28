//! Finding computers in the local network that share a folder with Zipline.
//!
//! Whoever searches sends a short question to everybody in the network. Computers that share answer with
//! their name and port. The answer is only a hint: it proves nothing, contains nothing about the shared
//! folders, and connecting still needs the code.

use super::PORT;
use crate::os;
use socket2::{Domain, Socket, Type};
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const QUESTION: &[u8; 9] = b"ZIPLINE?\x01";
const ANSWER: &[u8; 9] = b"ZIPLINE!\x01";
/// Questions are longer than any answer, so nobody can use this to flood a third computer.
const QUESTION_LEN: usize = 128;
const NAME_LEN: usize = 64;
/// How long to wait for answers.
const WAIT: Duration = Duration::from_millis(1200);

/// A computer that shares something right now.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Found {
    pub name: String,
    pub address: IpAddr,
    pub port: u16,
    pub windows: bool,
    id: [u8; 8],
}

/// Servers of this program, which it does not need to find.
static OWN: Mutex<Vec<[u8; 8]>> = Mutex::new(Vec::new());

fn random() -> [u8; 8] {
    let mut b = [0; 8];
    getrandom::fill(&mut b).expect("the system provides random numbers");
    b
}

/// Several servers on one computer all want to hear the questions. The system gives a question to everybody
/// to all of them if they agree to share the port.
fn listen(at: SocketAddr) -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::for_address(at), Type::DGRAM, None)?;
    if at.port() != 0 {
        s.set_reuse_address(true)?;
    }
    s.bind(&at.into())?;
    Ok(s.into())
}

/// Answers questions until it is dropped.
pub struct Responder {
    pub port: u16,
    id: [u8; 8],
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Responder {
    /// Listen on UDP port `ask` and announce the TCP port `share`.
    pub fn start(bind: IpAddr, ask: u16, share: u16) -> io::Result<Self> {
        let s = listen(SocketAddr::new(bind, ask))?;
        s.set_read_timeout(Some(Duration::from_millis(200)))?;
        let (port, id, stop) = (s.local_addr()?.port(), random(), Arc::new(AtomicBool::new(false)));
        OWN.lock().unwrap().push(id);
        let mut name = os::computer_name();
        while name.len() > NAME_LEN {
            name.pop();
        }
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0; 2048];
            while !stopped.load(Relaxed) {
                // Errors are timeouts, or say that an earlier answer did not arrive.
                let Ok((n, from)) = s.recv_from(&mut buf) else { continue };
                if n != QUESTION_LEN || !buf.starts_with(QUESTION) {
                    continue;
                }
                let head = [&ANSWER[..], &buf[9..17], &id, &share.to_be_bytes(), &[cfg!(windows) as u8]].concat();
                let _ = s.send_to(&[&head[..], name.as_bytes()].concat(), from);
            }
        });
        Ok(Self { port, id, stop, thread: Some(thread) })
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        OWN.lock().unwrap().retain(|i| *i != self.id);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_answer(data: &[u8], asked: &[u8; 8], from: IpAddr) -> Option<Found> {
    let rest = data.strip_prefix(&ANSWER[..])?.strip_prefix(&asked[..])?;
    let (head, name) = rest.split_at_checked(11)?;
    let name: String = String::from_utf8_lossy(name).chars().filter(|c| !c.is_control()).take(NAME_LEN).collect();
    Some(Found {
        name: if name.trim().is_empty() { from.to_string() } else { name.trim().into() },
        address: from,
        port: u16::from_be_bytes([head[8], head[9]]),
        windows: head[10] == 1,
        id: head[..8].try_into().unwrap(),
    })
}

/// Ask everybody in the networks this computer is part of. Takes a little more than a second.
pub fn search() -> Vec<Found> {
    let everybody = IpAddr::from(Ipv4Addr::BROADCAST);
    let mut ways = vec![];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(a) = i.addr
            && !a.ip.is_loopback()
        {
            // The address of the one network gets further than the general one on computers with several.
            ways.push((IpAddr::from(a.ip), SocketAddr::new(a.broadcast.map_or(everybody, IpAddr::from), PORT)));
            ways.push((IpAddr::from(a.ip), SocketAddr::new(everybody, PORT)));
        }
    }
    ask(&ways, WAIT)
}

/// Send the question from each address to its target, and collect the answers.
pub fn ask(ways: &[(IpAddr, SocketAddr)], wait: Duration) -> Vec<Found> {
    let mut question = [0; QUESTION_LEN];
    let asked = random();
    question[..9].copy_from_slice(QUESTION);
    question[9..17].copy_from_slice(&asked);
    let mut sockets = vec![];
    for (from, to) in ways {
        let open = || {
            let s = UdpSocket::bind((*from, 0))?;
            s.set_broadcast(true)?;
            s.set_nonblocking(true)?;
            io::Result::Ok(s)
        };
        sockets.extend(open().map(|s| (s, *to)));
    }
    let (start, mut sent, mut out) = (Instant::now(), 0, Vec::<Found>::new());
    let mut buf = [0; 2048];
    while start.elapsed() < wait && !sockets.is_empty() {
        // Networks may lose a question, so ask three times.
        if sent < 3 && start.elapsed() >= wait / 4 * sent {
            sockets.iter().for_each(|(s, to)| drop(s.send_to(&question, to)));
            sent += 1;
        }
        for (s, _) in &sockets {
            while let Ok((n, from)) = s.recv_from(&mut buf) {
                if let Some(f) = read_answer(&buf[..n], &asked, from.ip()) {
                    // A computer with several networks answers in each. One way to it is enough.
                    if out.len() < 256 && !out.iter().any(|o| o.id == f.id) {
                        out.push(f);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let own: HashSet<_> = OWN.lock().unwrap().iter().copied().collect();
    out.retain(|f| !own.contains(&f.id));
    out.sort_by_key(|f| (f.name.to_lowercase(), f.address));
    out
}

/// Keeps searching in the background until it is dropped.
pub struct Finder {
    found: Arc<Mutex<Vec<Found>>>,
    stop: Arc<AtomicBool>,
}

impl Finder {
    /// `notify` is called whenever the list has changed.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let f = Finder { found: Default::default(), stop: Default::default() };
        let (found, stop) = (f.found.clone(), f.stop.clone());
        std::thread::spawn(move || {
            let mut missed = 0;
            while !stop.load(Relaxed) {
                let new = search();
                let changed = {
                    let mut l = found.lock().unwrap();
                    // One lost answer must not make a computer blink in the list.
                    missed = if l.iter().all(|o| new.iter().any(|n| n.id == o.id)) { 0 } else { missed + 1 };
                    let keep = if missed < 3 { l.iter().filter(|o| !new.iter().any(|n| n.id == o.id)).cloned().collect() } else { vec![] };
                    let mut all = [new, keep].concat();
                    all.sort_by_key(|f| (f.name.to_lowercase(), f.address));
                    std::mem::replace(&mut *l, all.clone()) != all
                };
                if changed {
                    notify();
                }
                for _ in 0..40 {
                    if !stop.load(Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        f
    }

    pub fn found(&self) -> Vec<Found> {
        self.found.lock().unwrap().clone()
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_gets_an_answer_and_nonsense_does_not() {
        let here = IpAddr::from([127, 0, 0, 1]);
        let r = Responder::start(here, 0, 1234).unwrap();
        // Computers do not list themselves, so pretend that this is another one.
        let way = [(here, SocketAddr::new(here, r.port))];
        assert!(ask(&way, Duration::from_millis(200)).is_empty());
        OWN.lock().unwrap().clear();
        let l = ask(&way, Duration::from_millis(400));
        assert_eq!(l.len(), 1, "three questions are one computer");
        assert_eq!((l[0].address, l[0].port, l[0].windows), (here, 1234, cfg!(windows)));
        assert!(!l[0].name.is_empty());

        let s = UdpSocket::bind((here, 0)).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        s.send_to(QUESTION, (here, r.port)).unwrap();
        s.send_to(&[7; QUESTION_LEN], (here, r.port)).unwrap();
        assert!(s.recv(&mut [0; 200]).is_err());
        // Answers to somebody else's question, and names that would control a terminal.
        let answer = |asked: [u8; 8], name: &[u8]| [&ANSWER[..], &asked, &[0; 8], &[1, 2, 0], name].concat();
        assert!(read_answer(&answer([1; 8], b"x"), &[2; 8], here).is_none());
        assert_eq!(read_answer(&answer([1; 8], b"a\x1b[2Jb\n"), &[1; 8], here).unwrap().name, "a[2Jb");
        assert!(read_answer(&answer([1; 8], b"")[..20], &[1; 8], here).is_none());
    }

    #[test]
    fn two_servers_on_one_computer_can_both_listen() {
        let on = |ip: [u8; 4]| {
            let port = UdpSocket::bind((IpAddr::from(ip), 0)).unwrap().local_addr().unwrap().port();
            let r = [1, 2].map(|share| Responder::start(ip.into(), port, share).unwrap());
            (port, r)
        };
        on([127, 0, 0, 1]);
        // Windows would ask the user whether the test may use the network.
        if cfg!(target_os = "linux") {
            let (port, r) = on([0, 0, 0, 0]);
            // Servers of the same program are left out otherwise.
            OWN.lock().unwrap().retain(|i| !r.iter().any(|r| r.id == *i));
            let found = ask(&[([127, 0, 0, 1].into(), SocketAddr::from(([127, 255, 255, 255], port)))], Duration::from_millis(600));
            let mut ports: Vec<_> = found.iter().map(|f| f.port).collect();
            ports.sort();
            assert_eq!(ports, [1, 2]);
        }
    }
}

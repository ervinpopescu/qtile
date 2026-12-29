use crate::{Reply, Request};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{self, RecvFlags, SendFlags},
};
use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const LIMIT: usize = 1 << 20;
const TOO_LARGE: &str = "IPC frame exceeds 1 MiB";

fn deadline(timeout: Duration) -> io::Result<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

// Darwin rejects setsockopt after both writers close, even with unread data.
// Retry spurious readiness and signals without changing options or extending the call.
fn transfer(
    peer: &UnixStream,
    event: PollFlags,
    end: Instant,
    mut operation: impl FnMut() -> rustix::io::Result<usize>,
) -> io::Result<usize> {
    loop {
        let left = end
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        let wait = Timespec::try_from(left).map_err(|_| io::ErrorKind::InvalidInput)?;
        match poll(&mut [PollFd::new(peer, event)], Some(&wait)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => (),
        }
        match operation() {
            Err(Errno::AGAIN | Errno::INTR) => continue,
            result => return Ok(result?),
        }
    }
}

fn receive<T: DeserializeOwned>(peer: &UnixStream, end: Instant) -> io::Result<T> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let n = transfer(peer, PollFlags::IN, end, || {
            net::recv(peer, chunk.as_mut_slice(), RecvFlags::DONTWAIT).map(|(_, n)| n)
        })?;
        if n == 0 {
            // Keep serde_json's nesting limit. Never fall back to Python marshal.
            return Ok(serde_json::from_slice(&bytes)?);
        }
        if bytes.len() + n > LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, TOO_LARGE));
        }
        bytes.extend_from_slice(chunk.split_at(n).0);
    }
}

fn send(peer: &UnixStream, value: &impl Serialize, end: Instant) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, TOO_LARGE));
    }
    let mut rest = bytes.as_slice();
    let flags = SendFlags::DONTWAIT;
    #[cfg(target_os = "linux")]
    let flags = flags | SendFlags::NOSIGNAL;
    while !rest.is_empty() {
        let n = transfer(peer, PollFlags::OUT, end, || net::send(peer, rest, flags))?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        rest = rest.split_at(n).1;
    }
    peer.shutdown(Shutdown::Write)
}

/// Use one connected stream per call. EOF terminates both messages.
pub fn call(peer: &UnixStream, request: &Request, timeout: Duration) -> io::Result<Reply> {
    let end = deadline(timeout)?;
    send(peer, request, end)?;
    receive(peer, end)
}

pub fn read_request(peer: &UnixStream, timeout: Duration) -> io::Result<Request> {
    receive(peer, deadline(timeout)?)
}

pub fn send_reply(peer: &UnixStream, reply: &Reply, timeout: Duration) -> io::Result<()> {
    send(peer, reply, deadline(timeout)?)
}

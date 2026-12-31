//! Upstream length-prefixed (`!L`) JSON IPC framing and byte-0 auto-detection.

use crate::wire;
use rustix::{
    event::PollFlags,
    io::Errno,
    net::{self, RecvFlags, SendFlags},
};
use std::io::{self, Read};
use std::mem;
use std::os::unix::net::UnixStream;
use std::time::Instant;

pub const MAX_FRAME_BYTES: usize = wire::LIMIT;
pub const FRAMED_PREFIX: u8 = 0x00;
const HEADER_LEN: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framing {
    Legacy,
    Framed,
}

/// Distinguish 4-byte big-endian `!L` frames (`< 16 MiB`) from legacy JSON by byte 0.
pub fn detect_framing(first: u8) -> Option<Framing> {
    match first {
        FRAMED_PREFIX => Some(Framing::Framed),
        b'[' | b'{' | b' ' | b'\t' | b'\r' | b'\n' => Some(Framing::Legacy),
        _ => None,
    }
}

/// Validate a 4-byte big-endian frame length before allocating any body buffer.
pub fn decode_length(header: [u8; HEADER_LEN]) -> io::Result<usize> {
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty IPC frame",
        ));
    }
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, wire::TOO_LARGE));
    }
    Ok(len)
}

/// Prepend a 4-byte big-endian length prefix to a non-empty bounded payload.
pub fn encode_frame(payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty IPC frame",
        ));
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, wire::TOO_LARGE));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, wire::TOO_LARGE))?;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

#[derive(Debug)]
pub enum FrameRead {
    Pending,
    Complete(Vec<u8>),
    Eof,
    Error(io::Error),
}

/// Incremental non-blocking reader for 4-byte big-endian length-prefixed frames.
#[derive(Debug, Default)]
pub struct FrameReader {
    header: [u8; HEADER_LEN],
    header_len: usize,
    expected: usize,
    body: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_first_byte(first: u8) -> Self {
        let mut header = [0u8; HEADER_LEN];
        if let Some(slot) = header.get_mut(0) {
            *slot = first;
        }
        Self {
            header,
            header_len: 1,
            expected: 0,
            body: Vec::new(),
        }
    }

    pub fn is_idle(&self) -> bool {
        self.header_len == 0
    }

    /// Read at most `*budget` bytes without pre-allocating `expected` bytes up front.
    pub fn read_nonblocking(&mut self, stream: &UnixStream, budget: &mut usize) -> FrameRead {
        let mut chunk = [0u8; 8192];
        while *budget > 0 {
            if self.header_len < HEADER_LEN {
                let want = (HEADER_LEN - self.header_len).min(*budget);
                let Some(dst) = self.header.get_mut(self.header_len..self.header_len + want) else {
                    return FrameRead::Error(io::Error::other("invalid frame header state"));
                };
                match net::recv(stream, &mut *dst, RecvFlags::DONTWAIT) {
                    Ok((_, 0)) if self.is_idle() => return FrameRead::Eof,
                    Ok((_, 0)) => {
                        return FrameRead::Error(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated IPC frame header",
                        ));
                    }
                    Ok((_, n)) => {
                        *budget = budget.saturating_sub(n);
                        self.header_len += n;
                        if self.header_len == HEADER_LEN {
                            match decode_length(self.header) {
                                Ok(len) => self.expected = len,
                                Err(err) => return FrameRead::Error(err),
                            }
                        }
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => return FrameRead::Pending,
                    Err(err) => return FrameRead::Error(err.into()),
                }
                continue;
            }
            let remaining = self.expected.saturating_sub(self.body.len());
            let want = remaining.min(*budget).min(chunk.len());
            let Some(dst) = chunk.get_mut(..want) else {
                return FrameRead::Pending;
            };
            match net::recv(stream, &mut *dst, RecvFlags::DONTWAIT) {
                Ok((_, 0)) => {
                    return FrameRead::Error(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated IPC frame body",
                    ));
                }
                Ok((_, n)) => {
                    *budget = budget.saturating_sub(n);
                    if let Some(bytes) = dst.get(..n) {
                        self.body.extend_from_slice(bytes);
                    }
                    if self.body.len() == self.expected {
                        self.header_len = 0;
                        self.expected = 0;
                        return FrameRead::Complete(mem::take(&mut self.body));
                    }
                }
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => return FrameRead::Pending,
                Err(err) => return FrameRead::Error(err.into()),
            }
        }
        FrameRead::Pending
    }
}

fn recv_some(stream: &UnixStream, buf: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
    match deadline {
        Some(end) => wire::transfer(stream, PollFlags::IN, end, || {
            net::recv(stream, &mut *buf, RecvFlags::DONTWAIT).map(|(_, n)| n)
        }),
        None => loop {
            match (&*stream).read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        },
    }
}

/// Write a complete length-prefixed frame without half-closing the stream.
pub fn write_frame(stream: &UnixStream, payload: &[u8], deadline: Instant) -> io::Result<()> {
    let bytes = encode_frame(payload)?;
    let mut rest = bytes.as_slice();
    #[cfg(target_os = "linux")]
    let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = SendFlags::DONTWAIT;
    // Darwin ignores MSG_DONTWAIT on AF_UNIX stream sends; enable O_NONBLOCK temporarily.
    #[cfg(target_vendor = "apple")]
    let _nonblock = wire::Nonblock::enable(stream)?;
    while !rest.is_empty() {
        let n = wire::transfer(stream, PollFlags::OUT, deadline, || {
            net::send(stream, rest, flags)
        })?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        rest = rest.split_at(n).1;
    }
    Ok(())
}

/// Read one length-prefixed frame, returning `Ok(None)` on clean EOF at a frame boundary.
pub fn read_frame(stream: &UnixStream, deadline: Option<Instant>) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; HEADER_LEN];
    let mut header_len = 0;
    while header_len < HEADER_LEN {
        let Some(dst) = header.get_mut(header_len..) else {
            return Err(io::Error::other("invalid frame header state"));
        };
        let n = recv_some(stream, dst, deadline)?;
        if n == 0 {
            return if header_len == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated IPC frame header",
                ))
            };
        }
        header_len += n;
    }
    let expected = decode_length(header)?;
    let mut body = Vec::new();
    let mut chunk = [0u8; 8192];
    while body.len() < expected {
        let want = (expected - body.len()).min(chunk.len());
        let Some(dst) = chunk.get_mut(..want) else {
            return Err(io::Error::other("invalid frame body state"));
        };
        let n = recv_some(stream, dst, deadline)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated IPC frame body",
            ));
        }
        if let Some(bytes) = dst.get(..n) {
            body.extend_from_slice(bytes);
        }
    }
    Ok(Some(body))
}

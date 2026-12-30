//! Portable, non-blocking Unix domain socket IPC server and path discovery.

use crate::{
    Reply, Request, Status,
    envelope::{FramedMessage, decode_framed_message, encode_framed_reply},
    events::SubscribeRequest,
    frame::{self, FrameRead, FrameReader, Framing},
    wire::{LIMIT, TOO_LARGE},
};
use rustix::{
    fs::{FlockOperation, flock},
    io::Errno,
    net::{self, RecvFlags, SendFlags},
    process::geteuid,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::mem;
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::{
    fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    net::{SocketAddr, UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_DISPLAY_LEN: usize = 64;
const SOCK_PREFIX: &str = "qtilesocket.";

/// Return `$XDG_CACHE_HOME/qtile` when set and non-empty, else `$HOME/.cache/qtile`.
pub fn cache_dir(xdg_cache_home: Option<&OsStr>, home: Option<&OsStr>) -> io::Result<PathBuf> {
    let base = match xdg_cache_home.filter(|v| !v.is_empty()) {
        Some(xdg) => PathBuf::from(xdg),
        None => match home.filter(|v| !v.is_empty()) {
            Some(home) => PathBuf::from(home).join(".cache"),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "missing XDG_CACHE_HOME and HOME",
                ));
            }
        },
    };
    if !base.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache directory must be absolute",
        ));
    }
    Ok(base.join("qtile"))
}

/// Reject empty, overly long, or unsafe display names.
pub fn validate_display(display: &str) -> io::Result<()> {
    if display.is_empty()
        || display.len() > MAX_DISPLAY_LEN
        || display == "."
        || display.contains('/')
        || display.contains("..")
        || display.contains('\0')
        || display.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid IPC display name",
        ));
    }
    Ok(())
}

/// Build `<cache_dir>/qtilesocket.<display>` after validating the display name.
pub fn socket_path(
    display: &str,
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> io::Result<PathBuf> {
    validate_display(display)?;
    Ok(cache_dir(xdg_cache_home, home)?.join(format!("{SOCK_PREFIX}{display}")))
}

/// Match `libqtile/ipc.py::find_sockfile` order without creating directories.
pub fn discover_socket(
    explicit_display: Option<&str>,
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> io::Result<PathBuf> {
    if let Some(display) = explicit_display {
        return socket_path(display, xdg_cache_home, home);
    }
    if let Some(display) = wayland_display.filter(|d| !d.is_empty()) {
        return socket_path(display, xdg_cache_home, home);
    }
    if let Some(display) = x11_display.filter(|d| !d.is_empty()) {
        return socket_path(display, xdg_cache_home, home);
    }
    let dir = cache_dir(xdg_cache_home, home)?;
    for fallback in ["wayland-0", ":0"] {
        let candidate = dir.join(format!("{SOCK_PREFIX}{fallback}"));
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_socket() => return Ok(candidate),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "could not find IPC socket",
    ))
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let safe = !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'-'));
    if safe {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let meta = fs::symlink_metadata(dir)?;
    let euid = geteuid().as_raw();
    let msg = if !meta.is_dir() {
        format!(
            "IPC directory {} must be a 0700 directory owned by the current user",
            dir.display()
        )
    } else if meta.uid() != euid {
        format!(
            "IPC directory {} is owned by uid {}, expected uid {}; it must be owned by the current user with mode 0700",
            dir.display(),
            meta.uid(),
            euid
        )
    } else if meta.mode() & 0o777 != 0o700 {
        format!(
            "IPC directory {} has mode {:04o}, expected 0700; run: chmod 700 {}",
            dir.display(),
            meta.mode() & 0o777,
            shell_quote(dir)
        )
    } else {
        return Ok(());
    };
    Err(io::Error::new(io::ErrorKind::PermissionDenied, msg))
}

fn ensure_unoccupied(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "IPC socket path already exists",
        )),
        Err(e) => Err(e),
    }
}

fn lock_path_for(socket: &Path) -> PathBuf {
    let mut os = socket.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

struct LockFile {
    file: Option<File>,
    path: PathBuf,
    inode: (u64, u64),
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // Unlink only our lock inode while the fd stays open so no peer can lock it.
        if self.file.is_some()
            && fs::symlink_metadata(&self.path)
                .is_ok_and(|m| m.file_type().is_file() && (m.dev(), m.ino()) == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Limits applied by [`IpcServer`] per tick and per peer.
#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    pub max_peers: usize,
    pub max_accepts_per_tick: usize,
    pub max_io_bytes_per_tick: usize,
    pub idle_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_peers: 64,
            max_accepts_per_tick: 16,
            max_io_bytes_per_tick: 256 * 1024,
            idle_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerInterest {
    Read,
    Write,
    Wait,
    Closed,
}

/// Disposition returned by a request handler for [`IpcServer::service_peer_with`].
pub enum RequestAction {
    Reply(Reply),
    Subscribe(SubscribeRequest),
    Defer,
}

/// Result of servicing one peer when `subscribe` handoff is enabled.
#[derive(Debug)]
pub enum PeerOutcome {
    Interest(PeerInterest),
    Subscribe(UnixStream, SubscribeRequest),
}

enum PeerState {
    Detecting,
    ReadingLegacy(Vec<u8>),
    ReadingFramed(FrameReader),
    PendingDecode {
        framing: Framing,
        buf: Vec<u8>,
    },
    Waiting {
        framing: Framing,
    },
    Writing {
        buf: Vec<u8>,
        pos: usize,
        keep_open: bool,
    },
}

struct Peer {
    stream: UnixStream,
    state: PeerState,
    last_activity: Instant,
}

/// Non-blocking multi-peer IPC server with private socket ownership.
pub struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
    inode: (u64, u64),
    _lock: LockFile,
    config: ServerConfig,
    peers: BTreeMap<PeerId, Peer>,
    next_id: u64,
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // Remove only our bound socket inode before `_lock` drops.
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn error_reply(message: &str) -> Reply {
    Reply(Status::Exception, Value::String(message.into()))
}

fn encode_reply(reply: &Reply) -> Vec<u8> {
    match serde_json::to_vec(reply) {
        Ok(bytes) if bytes.len() <= LIMIT => bytes,
        Ok(_) => serde_json::to_vec(&error_reply("IPC reply exceeds 1 MiB")).unwrap_or_default(),
        Err(_) => serde_json::to_vec(&error_reply("IPC reply encoding failed")).unwrap_or_default(),
    }
}

fn encode_reply_for(framing: Framing, reply: &Reply) -> Vec<u8> {
    match framing {
        Framing::Legacy => encode_reply(reply),
        Framing::Framed => encode_framed_reply(reply),
    }
}

fn decode_and_handle(
    bytes: &[u8],
    handle: &mut impl FnMut(Request) -> RequestAction,
) -> RequestAction {
    match std::str::from_utf8(bytes) {
        Err(_) => RequestAction::Reply(error_reply("invalid UTF-8 IPC request")),
        Ok(text) => match serde_json::from_str::<Request>(text) {
            Err(_) => RequestAction::Reply(error_reply("invalid JSON IPC request")),
            Ok(request) => handle(request),
        },
    }
}

fn decode_and_handle_framed(
    bytes: &[u8],
    subscriber_room: bool,
    handle: &mut impl FnMut(Request) -> RequestAction,
) -> RequestAction {
    match decode_framed_message(bytes) {
        Ok(FramedMessage::Command(req)) => handle(req),
        Ok(FramedMessage::EventsSubscribe(events)) if subscriber_room => {
            RequestAction::Subscribe(SubscribeRequest::framed(events))
        }
        Ok(FramedMessage::EventsSubscribe(_)) => RequestAction::Reply(Reply(
            Status::CommandError,
            Value::String("subscriber limit reached".into()),
        )),
        Ok(FramedMessage::EventsUnsubscribe(_)) => RequestAction::Reply(Reply(
            Status::CommandError,
            Value::String("not subscribed to events".into()),
        )),
        Err(reply) => RequestAction::Reply(reply),
    }
}

impl IpcServer {
    /// Bind a new private `0600` IPC socket without reclaiming any existing path.
    pub fn bind(path: PathBuf, config: ServerConfig) -> io::Result<Self> {
        if config.max_accepts_per_tick == 0 || config.max_io_bytes_per_tick == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC per-tick limits must be non-zero",
            ));
        }
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC socket path must be an absolute file path",
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "IPC socket path has no parent")
            })?;
        // Validate socket path length before creating directories or lock files.
        SocketAddr::from_pathname(&path)?;
        ensure_private_dir(parent)?;
        ensure_unoccupied(&path)?;

        let lock_path = lock_path_for(&path);
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "IPC socket lock already exists",
                ));
            }
            Err(e) => return Err(e),
        };
        let lock_meta = file.metadata()?;
        let mut lock = LockFile {
            file: Some(file),
            path: lock_path,
            inode: (lock_meta.dev(), lock_meta.ino()),
        };
        if let Some(lock_fd) = lock.file.as_ref() {
            match flock(lock_fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(Errno::WOULDBLOCK) => {
                    lock.file = None;
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "IPC socket lock is held",
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure_unoccupied(&path)?;
        // Parent dir is verified 0700; chmod avoids mutating process-global umask across threads.
        let listener = UnixListener::bind(&path)?;
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_socket() || meta.uid() != geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bound IPC path is not a socket owned by the current user",
            ));
        }
        let server = Self {
            listener,
            path,
            inode: (meta.dev(), meta.ino()),
            _lock: lock,
            config,
            peers: BTreeMap::new(),
            next_id: 1,
        };
        fs::set_permissions(&server.path, Permissions::from_mode(0o600))?;
        server.listener.set_nonblocking(true)?;
        Ok(server)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn listener_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    pub fn peer_fd(&self, id: PeerId) -> Option<BorrowedFd<'_>> {
        self.peers.get(&id).map(|p| p.stream.as_fd())
    }

    pub fn peer_interest(&self, id: PeerId) -> PeerInterest {
        match self.peers.get(&id).map(|p| &p.state) {
            Some(
                PeerState::Detecting
                | PeerState::ReadingLegacy(_)
                | PeerState::ReadingFramed(_)
                | PeerState::PendingDecode { .. },
            ) => PeerInterest::Read,
            Some(PeerState::Waiting { .. }) => PeerInterest::Wait,
            Some(PeerState::Writing { .. }) => PeerInterest::Write,
            None => PeerInterest::Closed,
        }
    }

    /// Return whether `id` reached EOF and is waiting for decode budget.
    pub fn is_pending_decode(&self, id: PeerId) -> bool {
        matches!(
            self.peers.get(&id).map(|p| &p.state),
            Some(PeerState::PendingDecode { .. })
        )
    }

    pub fn peer_ids(&self) -> Vec<PeerId> {
        self.peers.keys().copied().collect()
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.peers
            .values()
            .filter_map(|p| p.last_activity.checked_add(self.config.idle_timeout))
            .min()
    }

    /// Accept up to `max_accepts_per_tick` pending clients, dropping overflow peers.
    pub fn accept_pending(&mut self, now: Instant) -> io::Result<Vec<PeerId>> {
        let mut accepted = Vec::new();
        let mut handled = 0;
        while handled < self.config.max_accepts_per_tick {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    handled += 1;
                    if self.peers.len() >= self.config.max_peers {
                        continue;
                    }
                    // Neither Linux accept() nor Darwin guarantees O_NONBLOCK inheritance.
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    // Darwin lacks MSG_NOSIGNAL; suppress SIGPIPE per accepted socket.
                    #[cfg(target_vendor = "apple")]
                    if net::sockopt::set_socket_nosigpipe(&stream, true).is_err() {
                        continue;
                    }
                    let id = PeerId(self.next_id);
                    self.next_id = self.next_id.wrapping_add(1);
                    self.peers.insert(
                        id,
                        Peer {
                            stream,
                            state: PeerState::Detecting,
                            last_activity: now,
                        },
                    );
                    accepted.push(id);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                    handled += 1;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) if !accepted.is_empty() => break,
                Err(e) => return Err(e),
            }
        }
        Ok(accepted)
    }

    /// Perform bounded non-blocking I/O for one peer and return its next interest.
    pub fn service_peer(
        &mut self,
        id: PeerId,
        now: Instant,
        handle: &mut impl FnMut(Request) -> Reply,
    ) -> PeerInterest {
        let mut budget = self.config.max_io_bytes_per_tick;
        self.service_peer_budgeted(id, now, &mut budget, handle)
    }

    /// Like [`Self::service_peer`], charging I/O and decoded request bytes to `budget`.
    ///
    /// A completed request stays in a pending-decode state (reporting
    /// [`PeerInterest::Read`], which stays ready at EOF under level-triggered
    /// polling) until `budget` covers its byte length, or at least one full
    /// `max_io_bytes_per_tick` so frames larger than the tick budget still
    /// make progress once per tick.
    pub fn service_peer_budgeted(
        &mut self,
        id: PeerId,
        now: Instant,
        budget: &mut usize,
        handle: &mut impl FnMut(Request) -> Reply,
    ) -> PeerInterest {
        match self.service_peer_budgeted_with(id, now, budget, &mut |req| {
            RequestAction::Reply(handle(req))
        }) {
            PeerOutcome::Interest(interest) => interest,
            PeerOutcome::Subscribe(_, _) => PeerInterest::Closed,
        }
    }

    /// Perform bounded non-blocking I/O for one peer, allowing deferred replies
    /// and `subscribe` stream handoff on EOF.
    pub fn service_peer_with(
        &mut self,
        id: PeerId,
        now: Instant,
        handle: &mut impl FnMut(Request) -> RequestAction,
    ) -> PeerOutcome {
        let mut budget = self.config.max_io_bytes_per_tick;
        self.service_peer_budgeted_with(id, now, &mut budget, handle)
    }

    /// Like [`Self::service_peer_budgeted`], allowing deferred replies and
    /// `subscribe` stream handoff on EOF or framed `events_subscribe`.
    pub fn service_peer_budgeted_with(
        &mut self,
        id: PeerId,
        now: Instant,
        budget: &mut usize,
        handle: &mut impl FnMut(Request) -> RequestAction,
    ) -> PeerOutcome {
        self.service_peer_budgeted_with_capacity(id, now, budget, true, handle)
    }

    /// Like [`Self::service_peer_budgeted_with`], checking subscriber capacity before handoff.
    pub fn service_peer_budgeted_with_capacity(
        &mut self,
        id: PeerId,
        now: Instant,
        budget: &mut usize,
        subscriber_room: bool,
        handle: &mut impl FnMut(Request) -> RequestAction,
    ) -> PeerOutcome {
        let Some(peer) = self.peers.get_mut(&id) else {
            return PeerOutcome::Interest(PeerInterest::Closed);
        };
        let mut close_peer = false;

        if matches!(peer.state, PeerState::Detecting) && *budget > 0 {
            let mut first = [0u8; 1];
            loop {
                match net::recv(&peer.stream, &mut first, RecvFlags::DONTWAIT) {
                    Ok((_, 0)) => {
                        close_peer = true;
                        break;
                    }
                    Ok((_, _)) => {
                        let [byte] = first;
                        peer.last_activity = now;
                        *budget = budget.saturating_sub(1);
                        peer.state = match frame::detect_framing(byte) {
                            Some(Framing::Legacy) => PeerState::ReadingLegacy(vec![byte]),
                            Some(Framing::Framed) => {
                                PeerState::ReadingFramed(FrameReader::with_first_byte(byte))
                            }
                            None => PeerState::Writing {
                                buf: encode_reply(&error_reply("invalid IPC frame prefix")),
                                pos: 0,
                                keep_open: false,
                            },
                        };
                        break;
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => return PeerOutcome::Interest(PeerInterest::Read),
                    Err(_) => {
                        close_peer = true;
                        break;
                    }
                }
            }
            if close_peer {
                self.peers.remove(&id);
                return PeerOutcome::Interest(PeerInterest::Closed);
            }
        }

        if let PeerState::ReadingLegacy(buf) = &mut peer.state {
            let mut chunk = [0u8; 8192];
            let mut transition = None;
            while *budget > 0 {
                let to_read = (*budget)
                    .min(chunk.len())
                    .min(LIMIT.saturating_sub(buf.len()).saturating_add(1));
                let Some(slot) = chunk.get_mut(..to_read) else {
                    break;
                };
                match net::recv(&peer.stream, &mut *slot, RecvFlags::DONTWAIT) {
                    Ok((_, 0)) => {
                        peer.last_activity = now;
                        transition = Some(PeerState::PendingDecode {
                            framing: Framing::Legacy,
                            buf: mem::take(buf),
                        });
                        break;
                    }
                    Ok((_, n)) => {
                        peer.last_activity = now;
                        *budget = budget.saturating_sub(n);
                        if buf.len().saturating_add(n) > LIMIT {
                            transition = Some(PeerState::Writing {
                                buf: encode_reply(&error_reply(TOO_LARGE)),
                                pos: 0,
                                keep_open: false,
                            });
                            break;
                        }
                        if let Some(bytes) = slot.get(..n) {
                            buf.extend_from_slice(bytes);
                        }
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => return PeerOutcome::Interest(PeerInterest::Read),
                    Err(_) => {
                        close_peer = true;
                        break;
                    }
                }
            }
            if close_peer {
                self.peers.remove(&id);
                return PeerOutcome::Interest(PeerInterest::Closed);
            }
            let Some(next) = transition else {
                return PeerOutcome::Interest(PeerInterest::Read);
            };
            peer.state = next;
        }

        if let PeerState::ReadingFramed(reader) = &mut peer.state {
            let before = *budget;
            match reader.read_nonblocking(&peer.stream, budget) {
                FrameRead::Pending => {
                    if *budget < before {
                        peer.last_activity = now;
                    }
                    return PeerOutcome::Interest(PeerInterest::Read);
                }
                FrameRead::Eof => {
                    self.peers.remove(&id);
                    return PeerOutcome::Interest(PeerInterest::Closed);
                }
                FrameRead::Error(err) => {
                    peer.last_activity = now;
                    peer.state = PeerState::Writing {
                        buf: encode_framed_reply(&error_reply(&err.to_string())),
                        pos: 0,
                        keep_open: false,
                    };
                }
                FrameRead::Complete(buf) => {
                    peer.last_activity = now;
                    peer.state = PeerState::PendingDecode {
                        framing: Framing::Framed,
                        buf,
                    };
                }
            }
        }

        if let PeerState::PendingDecode { framing, buf } = &peer.state {
            let framing = *framing;
            let cost = buf.len().max(1);
            // Defer legacy EOF frames until budget covers them (or a full tick).
            // Framed peers lack EOF so waiting in Reading would stall level-triggered epoll.
            if framing == Framing::Legacy && *budget < cost.min(self.config.max_io_bytes_per_tick) {
                return PeerOutcome::Interest(PeerInterest::Read);
            }
            *budget = budget.saturating_sub(cost);
            peer.last_activity = now;
            let action = match framing {
                Framing::Legacy => decode_and_handle(buf, handle),
                Framing::Framed => decode_and_handle_framed(buf, subscriber_room, handle),
            };
            match action {
                RequestAction::Reply(reply) => {
                    peer.state = PeerState::Writing {
                        buf: encode_reply_for(framing, &reply),
                        pos: 0,
                        keep_open: framing == Framing::Framed,
                    };
                }
                RequestAction::Subscribe(sub) => {
                    return match self.peers.remove(&id) {
                        Some(peer) => PeerOutcome::Subscribe(peer.stream, sub),
                        None => PeerOutcome::Interest(PeerInterest::Closed),
                    };
                }
                RequestAction::Defer => {
                    peer.state = PeerState::Waiting { framing };
                    return PeerOutcome::Interest(PeerInterest::Wait);
                }
            }
        }

        if matches!(peer.state, PeerState::Waiting { .. }) {
            return PeerOutcome::Interest(PeerInterest::Wait);
        }
        PeerOutcome::Interest(self.flush_peer(id, now, budget))
    }

    /// Supply the reply for a deferred peer and flush up to one tick of output.
    pub fn complete_peer(&mut self, id: PeerId, reply: &Reply, now: Instant) -> PeerInterest {
        let Some(peer) = self.peers.get_mut(&id) else {
            return PeerInterest::Closed;
        };
        let PeerState::Waiting { framing } = peer.state else {
            return self.peer_interest(id);
        };
        peer.state = PeerState::Writing {
            buf: encode_reply_for(framing, reply),
            pos: 0,
            keep_open: framing == Framing::Framed,
        };
        peer.last_activity = now;
        let mut budget = self.config.max_io_bytes_per_tick;
        self.flush_peer(id, now, &mut budget)
    }

    /// Drop a tracked peer immediately, returning whether it was present.
    pub fn close_peer(&mut self, id: PeerId) -> bool {
        self.peers.remove(&id).is_some()
    }

    fn flush_peer(&mut self, id: PeerId, now: Instant, budget: &mut usize) -> PeerInterest {
        let Some(peer) = self.peers.get_mut(&id) else {
            return PeerInterest::Closed;
        };
        let mut close_peer = false;
        let mut next_read = false;
        if let PeerState::Writing {
            buf,
            pos,
            keep_open,
            ..
        } = &mut peer.state
        {
            let flags = SendFlags::DONTWAIT;
            #[cfg(target_os = "linux")]
            let flags = flags | SendFlags::NOSIGNAL;
            // Accepted peers are always O_NONBLOCK, including on Darwin where MSG_DONTWAIT is ignored.
            while *pos < buf.len() && *budget > 0 {
                let end = (*pos).saturating_add(*budget).min(buf.len());
                let Some(slice) = buf.get(*pos..end) else {
                    break;
                };
                match net::send(&peer.stream, slice, flags) {
                    Ok(0) => {
                        close_peer = true;
                        break;
                    }
                    Ok(n) => {
                        *pos = (*pos).saturating_add(n);
                        *budget = budget.saturating_sub(n);
                        peer.last_activity = now;
                    }
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => break,
                    Err(_) => {
                        close_peer = true;
                        break;
                    }
                }
            }
            if !close_peer && *pos >= buf.len() {
                if *keep_open {
                    next_read = true;
                } else {
                    let _ = peer.stream.shutdown(Shutdown::Write);
                    close_peer = true;
                }
            }
        }

        if next_read {
            peer.state = PeerState::ReadingFramed(FrameReader::new());
            PeerInterest::Read
        } else if close_peer {
            self.peers.remove(&id);
            PeerInterest::Closed
        } else {
            PeerInterest::Write
        }
    }

    /// Drop peers that made no progress for at least `idle_timeout`.
    pub fn sweep_idle(&mut self, now: Instant) -> Vec<PeerId> {
        let expired: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, p)| {
                now.saturating_duration_since(p.last_activity) >= self.config.idle_timeout
            })
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.peers.remove(id);
        }
        expired
    }
}

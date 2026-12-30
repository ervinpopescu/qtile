//! Headless Wayland registry. No renderer or input devices are required.
use calloop::{
    EventLoop, Interest, Mode, PostAction,
    generic::Generic,
    signals::{Signal, Signals},
};
use qtile_core::OutputSize;
use rustix::fs::{FlockOperation, flock};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
    backend::ClientData,
    protocol::wl_output::{self, WlOutput},
};
use std::{
    env,
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::fd::{AsFd, BorrowedFd},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::{SocketAddr, UnixListener},
    },
    path::PathBuf,
    sync::Arc,
};

struct State;
struct Peer;
impl ClientData for Peer {}

struct Output {
    name: String,
    size: OutputSize,
}

impl GlobalDispatch<WlOutput, Output> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlOutput>,
        output: &Output,
        init: &mut DataInit<'_, Self>,
    ) {
        let wl = init.init(resource, ());
        let (width, height) = output.size.dimensions();
        wl.geometry(
            0,
            0,
            0,
            0,
            wl_output::Subpixel::Unknown,
            "Qtile".into(),
            "Headless".into(),
            wl_output::Transform::Normal,
        );
        wl.mode(
            wl_output::Mode::Current | wl_output::Mode::Preferred,
            width,
            height,
            60_000,
        );
        if wl.version() >= 4 {
            wl.name(output.name.clone());
            wl.description("Qtile headless output".into());
        }
        if wl.version() >= 2 {
            wl.scale(1);
            wl.done();
        }
    }
}

impl Dispatch<WlOutput, ()> for State {
    // The only request is release. The protocol library destroys the resource.
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlOutput,
        _: wl_output::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

struct LockFile {
    file: Option<File>,
    path: PathBuf,
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // Unlink while the lock fd is still open so another server cannot lock this inode.
        if self.file.is_some() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct BoundSocket {
    listener: UnixListener,
    socket_path: PathBuf,
    _lock: LockFile,
    name: String,
}

impl AsFd for BoundSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn listen() -> Result<BoundSocket, Box<dyn Error>> {
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or("missing XDG_RUNTIME_DIR")?);
    let meta = fs::symlink_metadata(&runtime)?;
    if !runtime.is_absolute()
        || !meta.is_dir()
        || meta.mode() & 0o777 != 0o700
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err("expected a private XDG_RUNTIME_DIR owned by the current user".into());
    }
    for i in 1..=32 {
        let name = format!("qtile-{i}");
        let socket_path = runtime.join(&name);
        let lock_path = socket_path.with_extension("lock");
        // Never reclaim an existing socket path.
        match socket_path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => return Err(e.into()),
        }
        // Validate the socket path before creating the lock file.
        SocketAddr::from_pathname(&socket_path)?;
        // Create the lock file atomically with mode 0600 so another server's lock is untouched.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let mut lock = LockFile {
            file: Some(file),
            path: lock_path,
        };
        if let Some(lock_fd) = lock.file.as_ref() {
            match flock(lock_fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    // Another process locked it before we could; leave its file alone.
                    lock.file = None;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        match socket_path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => return Err(e.into()),
        }
        // Restrict socket permissions atomically even under a permissive umask.
        let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
        let bound = UnixListener::bind(&socket_path);
        rustix::process::umask(previous);
        let listener = match bound {
            Ok(listener) => listener,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e.into()),
        };
        let socket = BoundSocket {
            listener,
            socket_path,
            _lock: lock,
            name,
        };
        socket.listener.set_nonblocking(true)?;
        return Ok(socket);
    }
    Err("no free display socket".into())
}

/// Announce the bound socket to the launcher on its dedicated pipe.
pub fn run(size: OutputSize, mut ready: impl Write) -> Result<(), Box<dyn Error>> {
    let signals = Signals::new(&[Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP])?;
    let mut events = EventLoop::<bool>::try_new()?;
    let handle = events.handle();
    handle.insert_source(signals, |_, _, stop| *stop = true)?;
    let mut display = Display::<State>::new()?;
    let mut clients = display.handle();
    let listener = listen()?;
    let name = listener.name.clone();
    clients.create_global::<State, WlOutput, _>(
        4,
        Output {
            name: name.clone(),
            size,
        },
    );
    handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, socket, _| {
            loop {
                match socket.listener.accept() {
                    Ok((stream, _)) => {
                        let _ = clients.insert_client(stream, Arc::new(Peer));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    // Watch a duplicate so the loop can poll the display without borrowing it during dispatch.
    let fd = display.as_fd().try_clone_to_owned()?;
    handle.insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, _| {
        Ok(PostAction::Continue)
    })?;
    writeln!(ready, "{name}")?;
    ready.flush()?;
    let mut state = State;
    let mut stop = false;
    while !stop {
        events.dispatch(None, &mut stop)?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
    }
    Ok(())
}

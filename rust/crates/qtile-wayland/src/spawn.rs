//! Non-blocking Wayland client spawner and reaper.
use std::{
    io::{self, ErrorKind},
    mem,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    ptr,
};

// shortcut: caps tracked children at 256 to bound memory, replace with per-child pidfd tracking in phase 2.
const MAX_TRACKED_CHILDREN: usize = 256;

/// Environment overrides applied to spawned Wayland clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildEnv {
    pub(crate) wayland_display: String,
    pub(crate) xdg_cache_home: Option<PathBuf>,
    pub(crate) xdg_runtime_dir: Option<PathBuf>,
}

/// Spawns isolated Wayland clients without a shell and reaps them non-blockingly.
#[derive(Debug)]
pub(crate) struct Spawner {
    env: ChildEnv,
    x11_display: Option<String>,
    children: Vec<Child>,
}

impl Spawner {
    /// Create a spawner using the given client environment overrides.
    pub(crate) fn new(env: ChildEnv) -> Self {
        Self {
            env,
            x11_display: None,
            children: Vec::new(),
        }
    }

    pub(crate) fn display(&self) -> Option<&str> {
        self.x11_display.as_deref()
    }

    /// Override `DISPLAY` on spawned children without mutating process-wide env.
    pub(crate) fn set_display(&mut self, display: Option<String>) {
        self.x11_display = display;
    }

    /// Reap exited children, enforce the tracked cap, spawn `argv` directly, and return its PID.
    pub(crate) fn spawn(&mut self, argv: &[String]) -> io::Result<u32> {
        let Some((program, args)) = argv.split_first() else {
            return Err(io::Error::new(ErrorKind::InvalidInput, "empty command"));
        };
        if program.is_empty() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "empty executable"));
        }
        let _ = self.reap();
        if self.children.len() >= MAX_TRACKED_CHILDREN {
            return Err(io::Error::other("tracked child limit reached"));
        }
        let mut cmd = Command::new(program);
        // shortcut: children inherit stderr and the compositor process group, isolate them in phase 2.
        cmd.args(args)
            .stdin(Stdio::null())
            // Keep spawned clients off the compositor's stdout readiness pipe.
            .stdout(Stdio::null())
            .env("WAYLAND_DISPLAY", &self.env.wayland_display)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("WAYLAND_DEBUG")
            .env_remove("SWAYSOCK")
            .env_remove("I3SOCK")
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .env_remove("LISTEN_FDNAMES");
        #[cfg(feature = "test-input")]
        cmd.env_remove("QTILE_TEST_INPUT");
        if let Some(display) = &self.x11_display {
            cmd.env("DISPLAY", display);
        } else {
            cmd.env_remove("DISPLAY");
        }
        if let Some(cache) = &self.env.xdg_cache_home {
            cmd.env("XDG_CACHE_HOME", cache);
        }
        if let Some(runtime) = &self.env.xdg_runtime_dir {
            cmd.env("XDG_RUNTIME_DIR", runtime);
        }
        isolate_child(&mut cmd);
        let child = cmd.spawn()?;
        let pid = child.id();
        self.children.push(child);
        Ok(pid)
    }

    /// Poll all tracked children without blocking, removing exited ones.
    pub(crate) fn reap(&mut self) -> Vec<(u32, io::Result<ExitStatus>)> {
        let mut reaped = Vec::new();
        let mut i = 0;
        while i < self.children.len() {
            let Some(child) = self.children.get_mut(i) else {
                break;
            };
            match child.try_wait() {
                Ok(None) => i += 1,
                Err(e) if e.kind() == ErrorKind::Interrupted => i += 1,
                Ok(Some(s)) => reaped.push((self.children.swap_remove(i).id(), Ok(s))),
                Err(e) => reaped.push((self.children.swap_remove(i).id(), Err(e))),
            }
        }
        reaped
    }

    /// Return the number of currently tracked child processes.
    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.children.len()
    }
}

/// Unblock signals masked by calloop's signalfd and mark stray fds close-on-exec.
#[allow(unsafe_code)]
fn isolate_child(cmd: &mut Command) {
    // SAFETY: The closure runs in the single-threaded child after fork and
    // before exec. It invokes only async-signal-safe signal-set routines,
    // `sigprocmask`, and the `close_range` syscall with `CLOSE_RANGE_CLOEXEC`
    // (leaving std's exec-error pipe open until execve and allocating nothing,
    // including `io::Error::last_os_error`). `CLOSE_RANGE_CLOEXEC` requires
    // Linux >= 5.11; any failure returns `Err` to fail closed instead of
    // leaking non-`CLOEXEC` descriptors.
    unsafe {
        cmd.pre_exec(|| {
            let mut set = mem::MaybeUninit::<libc::sigset_t>::uninit();
            if libc::sigemptyset(set.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
                if libc::sigaddset(set.as_mut_ptr(), sig) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::sigprocmask(libc::SIG_UNBLOCK, set.as_ptr(), ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let rc = libc::syscall(
                libc::SYS_close_range,
                3usize,
                libc::c_uint::MAX as usize,
                libc::CLOSE_RANGE_CLOEXEC as usize,
            );
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::tests::UMASK_LOCK;
    use std::{
        env,
        error::Error,
        fs::{self, DirBuilder},
        os::{
            fd::AsRawFd,
            unix::{fs::DirBuilderExt, net::UnixListener},
        },
        process, thread,
        time::{Duration, Instant},
    };

    type TestResult = Result<(), Box<dyn Error>>;
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> io::Result<Self> {
            let path = env::temp_dir().join(format!("qtile-spawn-{}-{label}", process::id()));
            let _ = fs::remove_dir_all(&path);
            let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_reap(spawner: &mut Spawner, pid: u32) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            for (reaped_pid, status) in spawner.reap() {
                if reaped_pid == pid {
                    return Ok(status?);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(format!("timed out waiting for pid {pid}").into())
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn test_env(cache: Option<PathBuf>, runtime: Option<PathBuf>) -> ChildEnv {
        ChildEnv {
            wayland_display: "qtile-test-1".to_owned(),
            xdg_cache_home: cache,
            xdg_runtime_dir: runtime,
        }
    }

    #[test]
    fn env_isolation_and_removal() -> TestResult {
        if env::var_os("QTILE_SPAWN_ENV_CHECK").is_none() {
            let mut child = {
                let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
                Command::new(env::current_exe()?)
                    .args(["--exact", "spawn::tests::env_isolation_and_removal"])
                    .env("QTILE_SPAWN_ENV_CHECK", "1")
                    .env("DISPLAY", ":99")
                    .env("WAYLAND_SOCKET", "42")
                    .env("WAYLAND_DEBUG", "1")
                    .env("SWAYSOCK", "/tmp/parent-sway.sock")
                    .env("I3SOCK", "/tmp/parent-i3.sock")
                    .env("WAYLAND_DISPLAY", "parent-wl")
                    .env("LISTEN_FDS", "1")
                    .env("LISTEN_PID", "99")
                    .env("LISTEN_FDNAMES", "sock")
                    .spawn()?
            };
            assert!(child.wait()?.success());
            return Ok(());
        }
        let dir = TempDir::new("env")?;
        let (out, cache, runtime) = (dir.0.join("env"), dir.0.join("cache"), dir.0.join("run"));
        let mut spawner = Spawner::new(test_env(Some(cache.clone()), Some(runtime.clone())));
        let script = r#"printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s' "${WAYLAND_DISPLAY-unset}" "${DISPLAY-unset}" "${WAYLAND_SOCKET-unset}" "${WAYLAND_DEBUG-unset}" "${SWAYSOCK-unset}" "${I3SOCK-unset}" "${XDG_CACHE_HOME-unset}" "${XDG_RUNTIME_DIR-unset}" "${LISTEN_FDS-unset}" "${LISTEN_PID-unset}" "${LISTEN_FDNAMES-unset}" > "$1""#;
        let cmd = argv(&["/bin/sh", "-c", script, "sh", &out.to_string_lossy()]);
        let pid = spawner.spawn(&cmd)?;
        assert!(wait_reap(&mut spawner, pid)?.success());
        assert_eq!(spawner.active_count(), 0);
        let expected = format!(
            "qtile-test-1|unset|unset|unset|unset|unset|{}|{}|unset|unset|unset",
            cache.to_string_lossy(),
            runtime.to_string_lossy()
        );
        assert_eq!(fs::read_to_string(&out)?, expected);
        Ok(())
    }

    #[test]
    fn rejects_invalid_and_missing_commands() -> TestResult {
        let mut spawner = Spawner::new(test_env(None, None));
        let kind = |r: io::Result<u32>| r.err().map(|e| e.kind());
        assert_eq!(kind(spawner.spawn(&[])), Some(ErrorKind::InvalidInput));
        assert_eq!(
            kind(spawner.spawn(&argv(&[""]))),
            Some(ErrorKind::InvalidInput)
        );
        let missing = argv(&["/nonexistent/qtile-spawn-missing"]);
        assert_eq!(kind(spawner.spawn(&missing)), Some(ErrorKind::NotFound));
        assert_eq!(spawner.active_count(), 0);
        let pid = spawner.spawn(&argv(&["/bin/true"]))?;
        assert!(wait_reap(&mut spawner, pid)?.success());
        assert_eq!(spawner.active_count(), 0);
        Ok(())
    }

    #[test]
    fn reap_is_non_blocking_and_clears_active_count() -> TestResult {
        let mut spawner = Spawner::new(test_env(None, None));
        let pid = spawner.spawn(&argv(&["/bin/sh", "-c", "sleep 1"]))?;
        assert_eq!(spawner.active_count(), 1);
        let start = Instant::now();
        assert!(spawner.reap().is_empty());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(spawner.active_count(), 1);
        assert!(wait_reap(&mut spawner, pid)?.success());
        assert_eq!(spawner.active_count(), 0);
        assert!(spawner.reap().is_empty());
        Ok(())
    }

    #[test]
    fn listener_fd_is_not_inherited_by_child() -> TestResult {
        let dir = TempDir::new("fd")?;
        let (sock, marker) = (dir.0.join("parent.sock"), dir.0.join("clean"));
        let listener = UnixListener::bind(&sock)?;
        let target = fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd()))?;
        let mut spawner = Spawner::new(test_env(None, None));
        let script = r#"for p in /proc/self/fd/*; do [ "$(readlink "$p" 2>/dev/null)" = "$1" ] && exit 1; done; : > "$2""#;
        let cmd = argv(&[
            "/bin/sh",
            "-c",
            script,
            "sh",
            &target.to_string_lossy(),
            &marker.to_string_lossy(),
        ]);
        let pid = spawner.spawn(&cmd)?;
        assert!(wait_reap(&mut spawner, pid)?.success());
        drop(listener);
        assert!(marker.exists());
        assert_eq!(spawner.active_count(), 0);
        Ok(())
    }

    #[test]
    fn unblocks_signalfd_mask_wakes_on_sigchld_and_strips_non_cloexec_fd() -> TestResult {
        if env::var_os("QTILE_SPAWN_SIG_CHECK").is_none() {
            // Block SIGCHLD before spawning so libtest's runner thread cannot steal it
            // from the child's signalfd (matching single-threaded startup in main).
            let mut child = {
                let _mask = calloop::signals::Signals::new(&[calloop::signals::Signal::SIGCHLD])?;
                let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
                Command::new(env::current_exe()?)
                    .args([
                        "--exact",
                        "--test-threads=1",
                        "spawn::tests::unblocks_signalfd_mask_wakes_on_sigchld_and_strips_non_cloexec_fd",
                    ])
                    .env("QTILE_SPAWN_SIG_CHECK", "1")
                    .spawn()?
            };
            assert!(child.wait()?.success());
            return Ok(());
        }
        let dir = TempDir::new("sig")?;
        let (status_file, sock, marker) = (
            dir.0.join("status"),
            dir.0.join("open.sock"),
            dir.0.join("clean"),
        );
        let mut events = calloop::EventLoop::<bool>::try_new()?;
        crate::display::attach_signals(&events.handle(), |stop| *stop = true)?;

        let listener = UnixListener::bind(&sock)?;
        rustix::io::fcntl_setfd(&listener, rustix::io::FdFlags::empty())?;
        let target = fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd()))?;

        // Use cp directly so no shell resets SIGCHLD before reading /proc/self/status.
        let mut spawner = Spawner::new(test_env(None, None));
        let pid = spawner.spawn(&argv(&[
            "cp",
            "/proc/self/status",
            &status_file.to_string_lossy(),
        ]))?;
        let mut stop = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out waiting for SIGCHLD wakeup")?;
            events.dispatch(Some(remaining), &mut stop)?;
            assert!(!stop, "SIGCHLD must not stop the event loop");
            assert!(
                Instant::now() < deadline,
                "SIGCHLD did not wake the event loop before timeout"
            );
            if let Some((_, res)) = spawner.reap().into_iter().find(|(p, _)| *p == pid) {
                assert!(res?.success());
                break;
            }
        }
        let text = fs::read_to_string(&status_file)?;
        let hex = text
            .lines()
            .find_map(|line| line.strip_prefix("SigBlk:"))
            .ok_or("missing SigBlk")?
            .trim();
        let blocked = u64::from_str_radix(hex, 16)?;
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            let bit = 1_u64 << u32::try_from(sig - 1)?;
            assert_eq!(blocked & bit, 0, "signal {sig} stayed blocked: {hex}");
        }

        let script = r#"for p in /proc/self/fd/*; do [ "$(readlink "$p" 2>/dev/null)" = "$1" ] && exit 1; done; : > "$2""#;
        let pid = spawner.spawn(&argv(&[
            "/bin/sh",
            "-c",
            script,
            "sh",
            &target.to_string_lossy(),
            &marker.to_string_lossy(),
        ]))?;
        assert!(wait_reap(&mut spawner, pid)?.success());
        drop(listener);
        assert!(marker.exists());
        Ok(())
    }
}

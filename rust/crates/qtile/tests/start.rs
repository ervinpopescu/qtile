#![cfg(all(target_os = "linux", feature = "wayland"))]

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::unix::{
    fs::PermissionsExt,
    net::{UnixListener, UnixStream},
};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn run_with_deadline(cmd: &mut Command, limit: Duration) -> io::Result<Output> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "child process timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output()
}

fn private_tempdir() -> io::Result<tempfile::TempDir> {
    // Socket paths must fit sun_path even under a long Cargo target directory.
    tempfile::Builder::new()
        .prefix("")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

fn dir_entries(path: &std::path::Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Ok(entries) => entries.collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

#[test]
fn bind_failure_does_not_claim_readiness_or_replace_occupied_paths() -> io::Result<()> {
    let runtime = private_tempdir()?;
    let cache = private_tempdir()?;
    let live = runtime.path().join("qtile-1");
    let _owner = UnixListener::bind(&live)?;
    for i in 2..=32 {
        fs::write(runtime.path().join(format!("qtile-{i}")), "occupied")?;
    }
    let mut start = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
    start
        .args([
            "start",
            "--backend",
            "headless",
            "--config",
            "../../fixtures/slice.toml",
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_CACHE_HOME", cache.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET");
    let limit = Duration::from_secs(5);
    let out = run_with_deadline(&mut start, limit)?;
    assert!(!out.status.success() && out.stdout.is_empty());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("no free display"), "{error}");
    UnixStream::connect(&live)?;
    for i in 2..=32 {
        assert_eq!(
            fs::read_to_string(runtime.path().join(format!("qtile-{i}")))?,
            "occupied"
        );
    }
    let long = runtime.path().join("x".repeat(108));
    fs::create_dir(&long)?;
    fs::set_permissions(&long, fs::Permissions::from_mode(0o700))?;
    start.env("XDG_RUNTIME_DIR", &long);
    let out = run_with_deadline(&mut start, limit)?;
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(fs::read_dir(&long)?.next().is_none(), "leaked lock file");
    fs::set_permissions(&long, fs::Permissions::from_mode(0o755))?;
    let out = run_with_deadline(&mut start, limit)?;
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("private XDG_RUNTIME_DIR"));
    Ok(())
}

#[test]
fn fd_exhaustion_cleans_up_lock_and_allows_restart() -> io::Result<()> {
    let runtime = private_tempdir()?;
    let cache = private_tempdir()?;
    let ipc_dir = cache.path().join("qtile");
    let mut saw_emfile = false;
    let mut started = false;
    let deadline = Duration::from_secs(5);
    for fd_limit in 5..=64 {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "ulimit -n \"$1\" && shift && exec \"$@\"",
            "_",
            &fd_limit.to_string(),
            env!("CARGO_BIN_EXE_qtile-rs"),
            "start",
            "--backend",
            "headless",
            "--config",
            "../../fixtures/slice.toml",
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_CACHE_HOME", cache.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let Some(stdout) = child.stdout.take() else {
            return Err(io::Error::other("missing child stdout"));
        };
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            let _ = tx.send(result);
        });
        let ready = match rx.recv_timeout(deadline) {
            Ok(res) => res?,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "child process timed out",
                ));
            }
        };
        let _ = reader.join();
        if ready.is_empty() {
            let wait_start = Instant::now();
            while child.try_wait()?.is_none() && wait_start.elapsed() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if child.try_wait()?.is_none() {
                let _ = child.kill();
            }
            let out = child.wait_with_output()?;
            assert!(!out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("Too many open files") {
                saw_emfile = true;
            }
            let leftover: Vec<_> = fs::read_dir(runtime.path())?.collect::<Result<_, _>>()?;
            assert!(
                leftover.is_empty(),
                "fd_limit={fd_limit} left runtime files behind ({err}): {leftover:?}"
            );
            let ipc_leftover = dir_entries(&ipc_dir)?;
            assert!(
                ipc_leftover.is_empty(),
                "fd_limit={fd_limit} left IPC files behind ({err}): {ipc_leftover:?}"
            );
            continue;
        }
        assert_eq!(ready.trim(), "qtile-1");
        let pid = child.id().to_string();
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        let stop = Instant::now();
        while child.try_wait()?.is_none() && stop.elapsed() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if child.try_wait()?.is_none() {
            let _ = child.kill();
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let leftover: Vec<_> = fs::read_dir(runtime.path())?.collect::<Result<_, _>>()?;
        assert!(leftover.is_empty(), "socket leaked on stop: {leftover:?}");
        let ipc_leftover = dir_entries(&ipc_dir)?;
        assert!(
            ipc_leftover.is_empty(),
            "IPC socket leaked on stop: {ipc_leftover:?}"
        );
        started = true;
        break;
    }
    assert!(
        saw_emfile,
        "expected at least one EMFILE failure during sweep"
    );
    assert!(
        started,
        "expected startup to succeed once fd limit is sufficient"
    );
    Ok(())
}

#[test]
fn bad_keymap_exits_cleanly_without_readiness_or_leaked_socket() -> io::Result<()> {
    let runtime = private_tempdir()?;
    let cache = private_tempdir()?;
    let mut start = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
    start
        .args([
            "start",
            "--backend",
            "headless",
            "--config",
            "../../fixtures/slice.toml",
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_CACHE_HOME", cache.path())
        .env("XKB_DEFAULT_RULES", "nonexistent-qtile-rules")
        .env("XKB_DEFAULT_LAYOUT", "nonexistent-qtile-layout")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET");
    let out = run_with_deadline(&mut start, Duration::from_secs(5))?;
    assert!(!out.status.success() && out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to load XKB keymap"), "{stderr}");
    assert!(
        fs::read_dir(runtime.path())?.next().is_none(),
        "leaked socket or lock file"
    );
    let ipc_leftover = dir_entries(&cache.path().join("qtile"))?;
    assert!(
        ipc_leftover.is_empty(),
        "leaked IPC socket or lock file: {ipc_leftover:?}"
    );
    Ok(())
}

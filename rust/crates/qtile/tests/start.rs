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

#[test]
fn invalid_config_starts_with_safe_defaults_and_logs_diagnostic() -> io::Result<()> {
    let runtime = private_tempdir()?;
    let cache = private_tempdir()?;
    let cfg_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let missing = cfg_dir.path().join("missing.toml");
    let syntax = cfg_dir.path().join("syntax.toml");
    fs::write(&syntax, "group=[{name='a'}]\nlayout=[\n")?;
    let inc_keys = cfg_dir.path().join("broken_keys.toml");
    fs::write(
        &inc_keys,
        "[[key]]\nbind = '$missing+h'\nrun = [{ cmd = 'root.next_layout' }]\n",
    )?;
    let broken_inc = cfg_dir.path().join("broken_inc.toml");
    fs::write(
        &broken_inc,
        "include=['broken_keys.toml']\nscreen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
    )?;
    let bad_mod = cfg_dir.path().join("bad_mod.toml");
    fs::write(
        &bad_mod,
        "screen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n[[key]]\nbind='bogus+h'\nrun=[{cmd='root.next_layout'}]\n",
    )?;
    let bad_sym = cfg_dir.path().join("bad_sym.toml");
    fs::write(
        &bad_sym,
        "screen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n[[key]]\nbind='mod4+NotARealKey'\nrun=[{cmd='root.next_layout'}]\n",
    )?;
    let no_screen = cfg_dir.path().join("no_screen.toml");
    fs::write(&no_screen, "group=[{name='a'}]\nlayout=[{type='max'}]\n")?;
    let huge_sym = cfg_dir.path().join("huge_sym.toml");
    fs::write(
        &huge_sym,
        format!(
            "screen=[{{width=800,height=600}}]\ngroup=[{{name='a'}}]\nlayout=[{{type='max'}}]\n[[key]]\nbind='mod4+{}'\nrun=[{{cmd='root.next_layout'}}]\n",
            "x".repeat(200_000)
        ),
    )?;

    let cases: [(&std::path::Path, &[&str]); 7] = [
        (&missing, &["missing.toml"]),
        (&syntax, &["syntax.toml", "line 2"]),
        (&broken_inc, &["broken_keys.toml", "line 2", "$missing"]),
        (&bad_mod, &["bad_mod.toml", "line 5", "bogus"]),
        (
            &bad_sym,
            &["bad_sym.toml", "line 5", "unknown key name", "NotARealKey"],
        ),
        (
            &no_screen,
            &["no_screen.toml", "expected at least one configured screen"],
        ),
        (
            &huge_sym,
            &["huge_sym.toml", "line 5", "unknown key name", "...\n"],
        ),
    ];
    let deadline = Duration::from_secs(5);
    for (path, needles) in cases {
        let check = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .args(["check", "--config"])
            .arg(path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()?;
        assert_eq!(check.status.code(), Some(2), "{}", path.display());
        let mut child = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .args(["start", "--backend", "headless", "--config"])
            .arg(path)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_CACHE_HOME", cache.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("WAYLAND_DEBUG")
            .env_remove("QTILE_TEST_INPUT")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("missing child stdout"));
        };
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            let _ = tx.send(BufReader::new(stdout).read_line(&mut line).map(|_| line));
        });
        let ready = match rx.recv_timeout(deadline) {
            Ok(Ok(line)) => line,
            other => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(match other {
                    Ok(Err(err)) => err,
                    _ => io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out starting {}", path.display()),
                    ),
                });
            }
        };
        let _ = reader.join();
        let pid = child.id().to_string();
        if ready.trim() == "qtile-1" {
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
        } else {
            let _ = child.kill();
        }
        let stop = Instant::now();
        while child.try_wait()?.is_none() && stop.elapsed() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if child.try_wait()?.is_none() {
            let _ = child.kill();
        }
        let out = child.wait_with_output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let xwayland_bytes: usize = stderr
            .lines()
            .filter(|line| line.starts_with("qtile: failed to set up xwayland"))
            .map(|line| line.len() + 1)
            .sum();
        let diag_bytes = out.stderr.len().saturating_sub(xwayland_bytes);
        assert!(
            diag_bytes <= 4096,
            "{}: config diagnostic {} bytes exceeds 4 KiB",
            path.display(),
            diag_bytes
        );
        assert!(
            xwayland_bytes <= 256,
            "{}: xwayland stderr {} bytes exceeds 256 B",
            path.display(),
            xwayland_bytes
        );
        assert_eq!(ready.trim(), "qtile-1", "{}: {stderr}", path.display());
        assert!(out.status.success(), "{}: {stderr}", path.display());
        assert!(
            stderr.contains("qtile: invalid config, using safe defaults:"),
            "{}: {stderr}",
            path.display()
        );
        for needle in needles {
            assert!(
                stderr.contains(needle),
                "{} missing {needle:?}: {stderr}",
                path.display()
            );
        }
        assert!(
            fs::read_dir(runtime.path())?.next().is_none(),
            "leaked socket or lock file for {}",
            path.display()
        );
        let ipc_leftover = dir_entries(&cache.path().join("qtile"))?;
        assert!(
            ipc_leftover.is_empty(),
            "leaked IPC socket or lock file for {}: {ipc_leftover:?}",
            path.display()
        );
    }
    Ok(())
}

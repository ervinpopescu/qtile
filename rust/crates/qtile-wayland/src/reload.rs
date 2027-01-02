//! Off-event-loop asynchronous config reload worker.

pub use crate::input::gesture::RuntimeGesture;
use calloop::ping::{self, Ping, PingSource};
use qtile_config::{
    Config, GeneralConfig, GestureBinding, InputConfig, KeyBinding, Layout as ConfigLayout,
    WaylandConfig,
};
use qtile_core::{
    OutputSize,
    keys::{KeyAction, KeyCombo, KeyMatcher},
    layout::Layout,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::retry_on_intr,
};
use smithay::input::keyboard::xkb;
#[cfg(test)]
use std::os::fd::OwnedFd;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::fd::{AsFd, BorrowedFd},
    panic,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Max diagnostic body bytes so prefix + body + newline stays within 4 KiB (`PIPE_BUF`).
pub(crate) const MAX_DIAGNOSTIC_BYTES: usize = 4000;
// shortcut: drops reload diagnostics past 16 queued lines when stderr stalls, expose a dropped-count metric in phase 2.
const LOG_QUEUE_CAP: usize = 16;
const LOG_ACK_WAIT: Duration = Duration::from_millis(250);

/// Trim trailing newlines and cap a diagnostic on a UTF-8 boundary with `...`.
pub(crate) fn truncate_diagnostic(err: &str) -> String {
    const SUFFIX: &str = "...";
    let trimmed = err.trim_end_matches('\n');
    if trimmed.len() <= MAX_DIAGNOSTIC_BYTES {
        return trimmed.to_owned();
    }
    let end = trimmed.floor_char_boundary(MAX_DIAGNOSTIC_BYTES - SUFFIX.len());
    format!("{}{SUFFIX}", trimmed.get(..end).unwrap_or_default())
}

fn format_log_line(prefix: &str, err: &str) -> String {
    format!("{prefix}{}\n", truncate_diagnostic(err))
}

fn write_all_fd(fd: BorrowedFd<'_>, mut buf: &[u8]) {
    while !buf.is_empty() {
        match retry_on_intr(|| rustix::io::write(fd, buf)) {
            Ok(n) if n > 0 => buf = buf.get(n..).unwrap_or_default(),
            _ => break,
        }
    }
}

pub(crate) fn write_if_ready(fd: BorrowedFd<'_>, buf: &[u8]) {
    let mut pfds = [PollFd::new(&fd, PollFlags::OUT)];
    let ready = retry_on_intr(|| poll(&mut pfds, Some(&Timespec::default())));
    if matches!(ready, Ok(1))
        && pfds
            .first()
            .is_some_and(|p| p.revents().contains(PollFlags::OUT))
    {
        let _ = retry_on_intr(|| rustix::io::write(fd, buf));
    }
}

/// Write a bounded startup fallback diagnostic if stderr is writable, without spawning threads.
pub fn log_startup_error(err: &str) {
    let line = format_log_line("qtile: invalid config, using safe defaults: ", err);
    let stderr = io::stderr();
    write_if_ready(stderr.as_fd(), line.as_bytes());
}

type LogMsg = (String, Option<SyncSender<()>>);

/// Bounded off-loop writer for reload diagnostics so a full stderr pipe never stalls the loop.
#[derive(Default)]
pub(crate) struct DiagLogger {
    tx: Mutex<Option<SyncSender<LogMsg>>>,
    #[cfg(test)]
    sink: Mutex<Option<OwnedFd>>,
}

impl DiagLogger {
    #[cfg(test)]
    pub(crate) fn set_sink(&self, fd: OwnedFd) {
        *self.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(fd);
    }

    /// Queue a bounded reload error; only off-loop callers may pass `wait = true`.
    pub(crate) fn log_reload_error(&self, err: &str, wait: bool) {
        let line = format_log_line("qtile: reload error: ", err);
        let (ack_tx, ack_rx) = if wait {
            let (tx, rx) = mpsc::sync_channel(1);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let sent = {
            let mut slot = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                let (tx, rx) = mpsc::sync_channel::<LogMsg>(LOG_QUEUE_CAP);
                #[cfg(test)]
                let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).take();
                let spawned = thread::Builder::new()
                    .name("qtile-reload-log".into())
                    .spawn(move || {
                        while let Ok((line, ack)) = rx.recv() {
                            // Write via AsFd so a stalled pipe never holds std's Stderr mutex.
                            let stderr = io::stderr();
                            #[cfg(test)]
                            let fd = sink.as_ref().map_or(stderr.as_fd(), AsFd::as_fd);
                            #[cfg(not(test))]
                            let fd = stderr.as_fd();
                            write_all_fd(fd, line.as_bytes());
                            drop(ack);
                        }
                    });
                if spawned.is_err() {
                    return;
                }
                *slot = Some(tx);
            }
            slot.as_ref()
                .is_some_and(|tx| tx.try_send((line, ack_tx)).is_ok())
        };
        if sent && let Some(rx) = ack_rx {
            let _ = rx.recv_timeout(LOG_ACK_WAIT);
        }
    }
}

/// Validated runtime config bundle ready to swap on the event loop thread.
pub struct PreparedConfig {
    pub screen: OutputSize,
    pub groups: Vec<(String, Vec<Layout>, usize)>,
    pub keys: KeyMatcher<KeyAction>,
    pub gestures: Vec<RuntimeGesture>,
    pub idle_timers: Vec<qtile_config::IdleTimerConfig>,
    pub general: GeneralConfig,
    pub wayland: WaylandConfig,
    pub inputs: BTreeMap<String, InputConfig>,
}

pub type ReloadResult = Result<PreparedConfig, String>;

/// Validate and canonicalize key bindings with `libxkbcommon` (Linux Wayland only).
///
/// `qtile-config` already checks the portable keysym subset and normalizes its
/// aliases via `qtile_core::keys::canonical_keysym_name` during parsing. This
/// pass verifies every symbol against `libxkbcommon`, normalizes the resolved
/// name with `xkb::keysym_get_name` and [`KeyCombo::new`], and rejects
/// duplicate canonical `(modifiers, keysym)` pairs using each binding's
/// recorded file and line.
pub fn validate_keys(
    keys: &[KeyBinding],
    root: Option<&Path>,
) -> Result<Vec<(KeyCombo, Vec<KeyAction>)>, String> {
    let mut seen = BTreeSet::new();
    let mut bindings = Vec::with_capacity(keys.len());
    for binding in keys {
        // Guard against NUL because xkbcommon's keysym_from_name unwraps CString::new.
        let sym = if binding.key.contains('\0') {
            xkb::Keysym::NoSymbol
        } else {
            xkb::keysym_from_name(&binding.key, xkb::KEYSYM_NO_FLAGS)
        };
        if sym == xkb::Keysym::NoSymbol {
            return Err(
                binding.format_error(&format!("unknown XKB keysym `{}`", binding.key), root)
            );
        }
        let (combo, actions) =
            KeyBinding::build(binding).map_err(|err| binding.format_error(&err, root))?;
        let combo = KeyCombo::new(combo.modifiers, xkb::keysym_get_name(sym));
        if !seen.insert(combo.clone()) {
            return Err(binding.format_error(
                &format!(
                    "duplicate key binding for XKB keysym `{}` (from `{}`)",
                    combo.keysym, binding.key
                ),
                root,
            ));
        }
        bindings.push((combo, actions));
    }
    Ok(bindings)
}

fn build_gestures(
    gestures: &[GestureBinding],
    root: Option<&Path>,
) -> Result<Vec<RuntimeGesture>, String> {
    let mut out = Vec::with_capacity(gestures.len());
    for binding in gestures {
        let (start, run) = binding
            .build_actions()
            .map_err(|err| binding.format_error(&err, root))?;
        out.push(RuntimeGesture {
            kind: binding.kind,
            trigger: binding.fingers.or(binding.button).unwrap_or(0),
            modifiers: binding.modifier_mask(),
            start,
            run,
            warp_pointer: binding.warp_pointer,
        });
    }
    Ok(out)
}

/// Validate portable session rules and Linux XKB keysyms, then build the runtime bundle.
///
/// Portable checks live in [`Config::validate_session`] so `qtile-rs check`, `start`,
/// and `reload` share them while `qtile-config` stays free of Smithay.
pub fn prepare(cfg: Config, root: Option<&Path>) -> ReloadResult {
    let screen = cfg.validate_session().map_err(|err| match root {
        Some(path) => format!("{}: {err}", path.display()),
        None => err,
    })?;
    let bindings = validate_keys(&cfg.keys, root)?;
    let gestures = build_gestures(&cfg.gestures, root)?;
    let groups = cfg
        .groups
        .into_iter()
        .map(|g| {
            let layouts = cfg.layouts.iter().map(ConfigLayout::build).collect();
            (g.name, layouts, g.layout_index)
        })
        .collect();
    Ok(PreparedConfig {
        screen,
        groups,
        keys: KeyMatcher::new(bindings),
        gestures,
        idle_timers: cfg.idle_timers,
        general: cfg.general,
        wayland: cfg.wayland,
        inputs: cfg.inputs,
    })
}

fn load_and_prepare(path: &Path) -> ReloadResult {
    let cfg = qtile_config::parse_file(path)?;
    prepare(cfg, Some(path))
}

/// Runs at most one background config parse at a time and wakes calloop on completion.
pub(crate) struct ReloadWorker {
    sender: SyncSender<ReloadResult>,
    receiver: Receiver<ReloadResult>,
    ping: Ping,
    logger: Arc<DiagLogger>,
    in_flight: Option<JoinHandle<()>>,
    #[cfg(test)]
    gate: Option<Receiver<()>>,
}

impl ReloadWorker {
    /// Create a worker and its fallible calloop wakeup source.
    pub(crate) fn new(logger: Arc<DiagLogger>) -> io::Result<(Self, PingSource)> {
        // Use make_ping directly because calloop::channel::channel panics on EMFILE.
        let (ping, source) = ping::make_ping()?;
        let (sender, receiver) = mpsc::sync_channel(1);
        Ok((
            Self {
                sender,
                receiver,
                ping,
                logger,
                in_flight: None,
                #[cfg(test)]
                gate: None,
            },
            source,
        ))
    }

    #[cfg(test)]
    pub(crate) fn hold_next(&mut self) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        self.gate = Some(rx);
        tx
    }

    pub(crate) fn start_reload(&mut self, path: PathBuf) -> Result<(), &'static str> {
        if self.in_flight.is_some() {
            return Err("reload already in progress");
        }
        let sender = self.sender.clone();
        let ping = self.ping.clone();
        let logger = Arc::clone(&self.logger);
        #[cfg(test)]
        let gate = self.gate.take();
        let handle = thread::Builder::new()
            .name("qtile-reload".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(gate) = gate {
                    let _ = gate.recv();
                }
                let result =
                    panic::catch_unwind(panic::AssertUnwindSafe(|| load_and_prepare(&path)))
                        .unwrap_or_else(|_| Err("reload worker panicked".into()))
                        .map_err(|err| {
                            let bounded = truncate_diagnostic(&err);
                            logger.log_reload_error(&bounded, true);
                            bounded
                        });
                let _ = sender.send(result);
                ping.ping();
            })
            .map_err(|_| "failed to spawn reload thread")?;
        self.in_flight = Some(handle);
        Ok(())
    }

    /// Take a finished reload result and join its worker thread.
    pub(crate) fn poll(&mut self) -> Option<ReloadResult> {
        let result = self.receiver.try_recv().ok()?;
        if let Some(handle) = self.in_flight.take() {
            let _ = handle.join();
        }
        Some(result)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::nested::tests::UMASK_LOCK;
    use calloop::EventLoop;
    use qtile_core::keys::{KeyDecision, Modifiers};
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use std::{error::Error, fs};

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;
    type Loop = EventLoop<'static, bool>;

    pub(crate) struct TempDir(PathBuf);
    impl TempDir {
        pub(crate) fn new() -> TestResult<Self> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("qtile-reload-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            fs::DirBuilder::new().mode(0o700).create(&p)?;
            Ok(Self(p))
        }
        pub(crate) fn write(&self, rel: &str, body: &[u8]) -> TestResult<PathBuf> {
            let p = self.0.join(rel);
            fs::write(&p, body)?;
            Ok(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> TestResult<(Loop, ReloadWorker)> {
        let events = EventLoop::<bool>::try_new()?;
        let (worker, source) = ReloadWorker::new(Arc::default())?;
        events
            .handle()
            .insert_source(source, |(), &mut (), ready| *ready = true)?;
        Ok((events, worker))
    }

    fn recv(events: &mut Loop, worker: &mut ReloadWorker) -> TestResult<ReloadResult> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut ready = false;
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out")?;
            events.dispatch(Some(left), &mut ready)?;
            if ready && let Some(res) = worker.poll() {
                return Ok(res);
            }
        }
    }

    #[test]
    fn loads_valid_config_off_thread() -> TestResult {
        let dir = TempDir::new()?;
        let body = b"screen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n\
            key=[{bind='mod4+Return',run=[{cmd='root.reload_config'}]}]\n";
        let path = dir.write("config.toml", body)?;
        let (mut events, mut worker) = setup()?;
        worker.start_reload(path)?;
        let mut cfg = recv(&mut events, &mut worker)??;
        assert_eq!(cfg.screen.dimensions(), (800, 600));
        assert_eq!(cfg.groups.first().map(|g| g.0.as_str()), Some("a"));
        assert!(matches!(
            cfg.keys.on_press(36, Modifiers::MOD4, "Return", false),
            KeyDecision::Consume(_)
        ));
        Ok(())
    }

    #[test]
    fn reports_broken_include_and_invalid_key_diagnostics() -> TestResult {
        let dir = TempDir::new()?;
        let inc = b"[[key]]\nbind='$missing+h'\nrun=[{cmd='root.next_layout'}]\n";
        dir.write("keys.toml", inc)?;
        let body = b"include=['keys.toml']\nscreen=[{width=800,height=600}]\n\
            group=[{name='a'}]\nlayout=[{type='max'}]\n";
        let main = dir.write("main.toml", body)?;
        let (mut events, mut worker) = setup()?;
        worker.start_reload(main.clone())?;
        let err = recv(&mut events, &mut worker)?.err().ok_or("no error")?;
        assert!(err.contains("keys.toml") && err.contains("line 2"), "{err}");
        assert!(err.contains("$missing"), "{err}");

        dir.write(
            "keys.toml",
            b"[[key]]\nbind='mod4+NotARealKey'\nrun=[{cmd='root.next_layout'}]\n",
        )?;
        worker.start_reload(main)?;
        let err = recv(&mut events, &mut worker)?.err().ok_or("no error")?;
        assert!(
            err.contains("keys.toml: line 2: unknown key name `NotARealKey`")
                && !err.contains("main.toml"),
            "{err}"
        );

        let two_screens = dir.write(
            "screens.toml",
            b"screen=[{width=800,height=600},{width=1024,height=768}]\n\
            group=[{name='a'}]\nlayout=[{type='max'}]\n",
        )?;
        worker.start_reload(two_screens)?;
        let cfg = recv(&mut events, &mut worker)??;
        assert_eq!(cfg.screen.dimensions(), (800, 600));

        let no_screens = dir.write(
            "no_screens.toml",
            b"group=[{name='a'}]\nlayout=[{type='max'}]\n",
        )?;
        worker.start_reload(no_screens)?;
        let err = recv(&mut events, &mut worker)?.err().ok_or("no error")?;
        assert!(
            err.contains("no_screens.toml")
                && err.contains("expected at least one configured screen"),
            "{err}"
        );

        let mut huge = Config::safe_default(OutputSize::new(800, 600).ok_or("size")?);
        huge.groups = (0..257)
            .map(|i| qtile_config::Group {
                name: format!("g{i}"),
                layout_index: 0,
                screen_affinity: None,
            })
            .collect();
        huge.layouts = (0..256)
            .map(|_| ConfigLayout::Max(Default::default()))
            .collect();
        let err = prepare(huge, None).err().ok_or("no error")?;
        assert!(err.contains("layout instances exceed"), "{err}");

        let exact = "a".repeat(MAX_DIAGNOSTIC_BYTES);
        assert_eq!(truncate_diagnostic(&format!("{exact}\n\n")), exact);
        let wide = format!(
            "{}{}",
            "a".repeat(MAX_DIAGNOSTIC_BYTES - 4),
            "\u{1f600}tail"
        );
        let cut = truncate_diagnostic(&wide);
        assert_eq!(cut.len(), MAX_DIAGNOSTIC_BYTES - 1);
        assert!(cut.ends_with("..."));
        Ok(())
    }

    #[test]
    fn canonicalizes_xkb_aliases_and_rejects_duplicates() -> TestResult {
        let dir = TempDir::new()?;
        let main = dir.write(
            "main.toml",
            b"include=['keys.toml']\nscreen=[{width=800,height=600}]\n\
            group=[{name='a'}]\nlayout=[{type='max'}]\n",
        )?;
        dir.write(
            "keys.toml",
            b"[[key]]\nbind='mod4+Page_Up'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+Page_Down'\nrun=[{cmd='root.prev_layout'}]\n\
            [[key]]\nbind='mod4+shift+Prior'\nrun=[{cmd='root.reload_config'}]\n",
        )?;
        let mut parsed = qtile_config::parse_file(&main)?;
        let validated = validate_keys(&parsed.keys, Some(&main))?;
        let names: Vec<&str> = validated.iter().map(|(c, _)| c.keysym.as_str()).collect();
        assert_eq!(names, ["Prior", "Next", "Prior"]);

        let (mut events, mut worker) = setup()?;
        worker.start_reload(main.clone())?;
        let mut cfg = recv(&mut events, &mut worker)??;
        for (code, mods, sym) in [
            (112, Modifiers::MOD4, "Prior"),
            (112, Modifiers::MOD4, "Page_Up"),
            (117, Modifiers::MOD4, "Next"),
            (112, Modifiers::MOD4 | Modifiers::SHIFT, "Prior"),
        ] {
            assert!(matches!(
                cfg.keys.on_press(code, mods, sym, false),
                KeyDecision::Consume(_)
            ));
            assert!(cfg.keys.on_release(code));
        }

        // Exercise libxkbcommon validation directly for symbols outside the portable parser subset.
        parsed.keys.get_mut(0).ok_or("missing key 0")?.key = "a".into();
        parsed.keys.get_mut(1).ok_or("missing key 1")?.key = "U0061".into();
        let err = validate_keys(&parsed.keys, Some(&main))
            .err()
            .ok_or("no error")?;
        assert!(
            err.contains("keys.toml: line 5: duplicate key binding for XKB keysym `a`")
                && !err.contains("main.toml"),
            "{err}"
        );
        parsed.keys.get_mut(0).ok_or("missing key 0")?.key = "NotARealKey".into();
        let err = validate_keys(&parsed.keys, Some(&main))
            .err()
            .ok_or("no error")?;
        assert!(
            err.contains("keys.toml: line 2: unknown XKB keysym `NotARealKey`")
                && !err.contains("main.toml"),
            "{err}"
        );

        for (first, second) in [("Page_Up", "Prior"), ("Prior", "Page_Up")] {
            let dup = format!(
                "[[key]]\nbind='mod4+{first}'\nrun=[{{cmd='root.next_layout'}}]\n\
                [[key]]\nbind='mod4+{second}'\nrun=[{{cmd='root.prev_layout'}}]\n"
            );
            dir.write("keys.toml", dup.as_bytes())?;
            worker.start_reload(main.clone())?;
            let err = recv(&mut events, &mut worker)?.err().ok_or("no error")?;
            let expected = format!("keys.toml: line 5: duplicate key binding `mod4+{second}`");
            assert!(
                err.contains(&expected) && !err.contains("main.toml"),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_concurrent_reload_and_retries_after_finish() -> TestResult {
        let dir = TempDir::new()?;
        let path = dir.write(
            "c.toml",
            b"screen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
        )?;
        let (mut events, mut worker) = setup()?;
        worker.start_reload(path.clone())?;
        let dup = worker.start_reload(path.clone());
        assert_eq!(dup, Err("reload already in progress"));
        let _ = recv(&mut events, &mut worker)??;
        worker.start_reload(path)?;
        let _ = recv(&mut events, &mut worker)??;
        Ok(())
    }
}

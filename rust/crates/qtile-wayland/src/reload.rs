//! Off-event-loop asynchronous config reload worker.

use calloop::channel::{self, Channel, Sender};
use qtile_config::{Config, KeyAction};
use qtile_core::{
    keys::{KeyCombo, Modifiers},
    layout::Layout,
};
use std::{path::PathBuf, thread};

/// Validated runtime config bundle ready to swap on the event loop thread.
pub struct PreparedConfig {
    pub groups: Vec<(String, Vec<Layout>, usize)>,
    pub keys: Vec<(KeyCombo, Vec<KeyAction>)>,
}

pub type ReloadResult = Result<PreparedConfig, String>;

fn prepare(cfg: Config) -> ReloadResult {
    if cfg.groups.is_empty() {
        return Err("missing or empty group".into());
    }
    let mut groups = Vec::with_capacity(cfg.groups.len());
    for g in cfg.groups {
        if cfg.layouts.get(g.layout_index).is_none() {
            return Err(format!("group `{}` layout_index out of range", g.name));
        }
        let layouts = cfg
            .layouts
            .iter()
            .map(qtile_config::Layout::build)
            .collect();
        groups.push((g.name, layouts, g.layout_index));
    }
    let keys = cfg
        .keys
        .into_iter()
        .map(|b| {
            let mods = Modifiers::from_modifiers(b.modifiers.iter().copied());
            (KeyCombo::new(mods, b.key), b.actions)
        })
        .collect();
    Ok(PreparedConfig { groups, keys })
}

/// Runs at most one background config parse at a time over a calloop channel.
pub struct ReloadWorker {
    sender: Sender<ReloadResult>,
    in_flight: bool,
}

impl ReloadWorker {
    pub fn new() -> (Self, Channel<ReloadResult>) {
        let (sender, channel) = channel::channel();
        (
            Self {
                sender,
                in_flight: false,
            },
            channel,
        )
    }

    pub fn start_reload(&mut self, path: PathBuf) -> Result<(), &'static str> {
        if self.in_flight {
            return Err("reload already in progress");
        }
        let sender = self.sender.clone();
        self.in_flight = true;
        let spawned = thread::Builder::new()
            .name("qtile-reload".into())
            .spawn(move || {
                let _ = sender.send(qtile_config::parse_file(&path).and_then(prepare));
            });
        if spawned.is_err() {
            self.in_flight = false;
            return Err("failed to spawn reload thread");
        }
        Ok(())
    }

    pub fn finish_reload(&mut self) {
        self.in_flight = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::{EventLoop, channel::Event};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use std::{error::Error, fs};

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;
    type Loop = EventLoop<'static, Option<ReloadResult>>;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> TestResult<Self> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("qtile-reload-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p)?;
            Ok(Self(p))
        }
        fn write(&self, rel: &str, body: &[u8]) -> TestResult<PathBuf> {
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
        let events = EventLoop::<Option<ReloadResult>>::try_new()?;
        let (worker, channel) = ReloadWorker::new();
        events.handle().insert_source(channel, |evt, (), slot| {
            if let Event::Msg(res) = evt {
                *slot = Some(res);
            }
        })?;
        Ok((events, worker))
    }

    fn recv(events: &mut Loop, worker: &mut ReloadWorker) -> TestResult<ReloadResult> {
        let mut slot = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while slot.is_none() {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out")?;
            events.dispatch(Some(left), &mut slot)?;
        }
        worker.finish_reload();
        slot.ok_or_else(|| "missing reload result".into())
    }

    #[test]
    fn loads_valid_config_off_thread() -> TestResult {
        let dir = TempDir::new()?;
        let body = b"group=[{name='a'}]\nlayout=[{type='max'}]\n\
            key=[{bind='mod4+Return',run=[{cmd='root.reload_config'}]}]\n";
        let path = dir.write("config.toml", body)?;
        let (mut events, mut worker) = setup()?;
        worker.start_reload(path)?;
        let cfg = recv(&mut events, &mut worker)??;
        assert_eq!(cfg.groups.first().map(|g| g.0.as_str()), Some("a"));
        let key = cfg.keys.first().map(|(c, _)| (c.modifiers, &*c.keysym));
        assert_eq!(key, Some((Modifiers::MOD4, "Return")));
        Ok(())
    }

    #[test]
    fn reports_broken_include_with_file_and_line() -> TestResult {
        let dir = TempDir::new()?;
        let inc = b"[[key]]\nbind='$missing+h'\nrun=[{cmd='root.next_layout'}]\n";
        dir.write("keys.toml", inc)?;
        let body = b"include=['keys.toml']\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n";
        let main = dir.write("main.toml", body)?;
        let (mut events, mut worker) = setup()?;
        worker.start_reload(main)?;
        let err = recv(&mut events, &mut worker)?.err().ok_or("no error")?;
        assert!(err.contains("keys.toml") && err.contains("line 2"), "{err}");
        assert!(err.contains("$missing"), "{err}");
        Ok(())
    }

    #[test]
    fn rejects_concurrent_reload_and_retries_after_finish() -> TestResult {
        let dir = TempDir::new()?;
        let path = dir.write("c.toml", b"group=[{name='a'}]\nlayout=[{type='max'}]\n")?;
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

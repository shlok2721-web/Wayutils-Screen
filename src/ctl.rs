//! Tiny control channel for a running session.
//!
//! A session listens on `$XDG_RUNTIME_DIR/wayutils-screen.sock`. Anything
//! that can run a command can drive it: `Wayutils-Screen --ctl copy`. That is
//! what the temporary compositor key bindings (Hyprland/Sway) run, and what
//! you can bind permanently in niri, river, etc.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::cli::CtlAction;

/// Same path for the session and for `--ctl`, even when one of them was
/// started by the compositor with a slimmer environment (no XDG_RUNTIME_DIR).
pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| {
            let run = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
            run.is_dir().then_some(run)
        })
        .unwrap_or_else(std::env::temp_dir);
    dir.join("wayutils-screen.sock")
}

/// Client side of `--ctl <action>`.
pub fn send(action: CtlAction) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path())
        .context("no running Wayutils-Screen session to control")?;
    writeln!(stream, "{}", action.name()).context("failed to send the action")?;
    Ok(())
}

/// Listens for `--ctl` actions until dropped.
pub struct Server {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    path: PathBuf,
}

impl Server {
    pub fn start(on_action: Arc<dyn Fn(CtlAction) + Send + Sync>) -> Result<Self> {
        let path = socket_path();
        if UnixStream::connect(&path).is_ok() {
            bail!("another Wayutils-Screen session already owns the control socket");
        }
        let _ = std::fs::remove_file(&path); // stale socket from a crashed run
        let listener = UnixListener::bind(&path).context("failed to bind the control socket")?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut line = String::new();
                        if BufReader::new(stream).read_line(&mut line).is_ok() {
                            match CtlAction::from_name(&line) {
                                Some(action) => {
                                    eprintln!("Hotkey received: {}", action.name());
                                    on_action(action)
                                }
                                None => log::warn!("unknown control action {:?}", line.trim()),
                            }
                        }
                    }
                    Err(_) => thread::sleep(Duration::from_millis(30)),
                }
            }
        });
        Ok(Self {
            stop,
            handle: Some(handle),
            path,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

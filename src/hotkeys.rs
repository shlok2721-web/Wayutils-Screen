//! Global Ctrl+Shift+<letter> hotkeys that work without keyboard focus, for
//! as long as a session (screenshot capture or recording) is running.
//!
//! Wayland has no universal "grab a global key" call, so the best mechanism
//! for the running compositor is used:
//!
//! * **Hyprland** - temporary `hyprctl keyword bind`s, removed on exit.
//! * **Sway** - temporary `swaymsg bindsym`s, removed on exit.
//! * **Everything else** (KDE Plasma, GNOME 48+, ...) - the
//!   `org.freedesktop.portal.GlobalShortcuts` desktop portal.
//! * **No luck** (e.g. niri, river): a notification explains that you can
//!   bind `Wayutils-Screen --ctl <action>` in your compositor config.
//!
//! The compositor binds simply run `Wayutils-Screen --ctl <action>`, which
//! talks to the session through [`crate::ctl`].
//!
//! Keys: Ctrl+Shift+C copy, S save, E edit, R record, P pause, Q quit while
//! capturing a screenshot; only S, P and Q (save, pause, quit/discard) while
//! recording.

use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use crate::cli::CtlAction;
use crate::ctl;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyMode {
    /// Scrolling screenshot session: copy, save, edit, record, pause, quit.
    Capture,
    /// Video recording: save, pause, quit.
    Recording,
}

/// Actions bound in each mode.
pub fn actions_for(mode: HotkeyMode) -> &'static [CtlAction] {
    match mode {
        HotkeyMode::Capture => &[
            CtlAction::Copy,
            CtlAction::Save,
            CtlAction::Edit,
            CtlAction::Record,
            CtlAction::Pause,
            CtlAction::Quit,
        ],
        HotkeyMode::Recording => &[CtlAction::Save, CtlAction::Pause, CtlAction::Quit],
    }
}

/// Keeps the hotkeys registered; dropping it unbinds everything.
pub struct Hotkeys {
    cleanups: Vec<Box<dyn FnOnce() + Send>>,
    _server: Option<ctl::Server>,
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        for cleanup in self.cleanups.drain(..) {
            cleanup();
        }
        // `_server` drops afterwards and removes the socket.
    }
}

/// Registers the hotkeys for `mode`. Never fails: if nothing can be
/// registered the session just runs without global hotkeys.
pub fn start(mode: HotkeyMode, on_action: Arc<dyn Fn(CtlAction) + Send + Sync>) -> Hotkeys {
    let mut hotkeys = Hotkeys {
        cleanups: Vec::new(),
        _server: None,
    };

    match ctl::Server::start(on_action.clone()) {
        Ok(server) => hotkeys._server = Some(server),
        Err(err) => {
            log::warn!("global hotkeys disabled: {err}");
            return hotkeys;
        }
    }

    let actions = actions_for(mode);
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "Wayutils-Screen".to_string());

    let result = if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        bind_hyprland(&exe, actions)
    } else if std::env::var_os("SWAYSOCK").is_some() {
        bind_sway(&exe, actions)
    } else {
        bind_portal(actions, on_action)
    };

    match result {
        Ok(cleanup) => hotkeys.cleanups.push(cleanup),
        Err(err) => {
            log::warn!("global hotkeys unavailable: {err:#}");
            crate::record::notify(
                "Wayutils-Screen",
                "Global hotkeys aren't available on this compositor. Bind \
                 `Wayutils-Screen --ctl copy|save|edit|record|pause|quit` in its config.",
            );
        }
    }
    hotkeys
}

type Cleanup = Box<dyn FnOnce() + Send>;

// ---------------------------------------------------------------- Hyprland

fn hypr_combo(action: CtlAction) -> String {
    format!("CTRL SHIFT, {}", action.key())
}

fn bind_hyprland(exe: &str, actions: &'static [CtlAction]) -> Result<Cleanup> {
    for &action in actions {
        let spec = format!(
            "{}, exec, '{}' --ctl {}",
            hypr_combo(action),
            exe,
            action.name()
        );
        run_ok("hyprctl", &["keyword", "bind", &spec])?;
    }
    Ok(Box::new(move || {
        for &action in actions {
            let _ = run_ok("hyprctl", &["keyword", "unbind", &hypr_combo(action)]);
        }
    }))
}

// -------------------------------------------------------------------- Sway

fn sway_combo(action: CtlAction) -> String {
    format!("Ctrl+Shift+{}", action.key())
}

fn bind_sway(exe: &str, actions: &'static [CtlAction]) -> Result<Cleanup> {
    for &action in actions {
        let command = format!("'{}' --ctl {}", exe, action.name());
        run_ok(
            "swaymsg",
            &["bindsym", &sway_combo(action), "exec", &command],
        )?;
    }
    Ok(Box::new(move || {
        for &action in actions {
            let _ = run_ok("swaymsg", &["unbindsym", &sway_combo(action)]);
        }
    }))
}

fn run_ok(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // hyprctl reports errors on stdout with a zero exit status.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.trim();
    if program == "hyprctl" && !first.is_empty() && first != "ok" {
        bail!("hyprctl {} failed: {first}", args.join(" "));
    }
    Ok(())
}

// ------------------------------------------------- XDG GlobalShortcuts portal

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";

fn bind_portal(
    actions: &'static [CtlAction],
    on_action: Arc<dyn Fn(CtlAction) + Send + Sync>,
) -> Result<Cleanup> {
    use zbus::blocking::Connection;

    let conn = Connection::session().context("no D-Bus session bus")?;
    let active = Arc::new(AtomicBool::new(true));
    // Filled by the portal thread once the session exists, so cleanup can
    // close it even if the user is still looking at the permission dialog.
    let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    {
        let conn = conn.clone();
        let active = active.clone();
        let session = session.clone();
        thread::spawn(move || {
            if let Err(err) = portal_thread(&conn, actions, on_action, &active, &session, &ready_tx)
            {
                let _ = ready_tx.send(Err(format!("{err:#}")));
            }
        });
    }

    // Quick portal answers are reported; a slow one (permission dialog) is
    // assumed fine and keeps working in the background.
    match ready_rx.recv_timeout(Duration::from_millis(1500)) {
        Ok(Err(msg)) => return Err(anyhow!(msg)),
        Ok(Ok(())) | Err(_) => {}
    }

    Ok(Box::new(move || {
        active.store(false, Ordering::SeqCst);
        let path = session.lock().ok().and_then(|g| g.clone());
        if let Some(path) = path {
            let _ = conn.call_method(
                Some(PORTAL_DEST),
                path.as_str(),
                Some("org.freedesktop.portal.Session"),
                "Close",
                &(),
            );
        }
    }))
}

fn portal_thread(
    conn: &zbus::blocking::Connection,
    actions: &'static [CtlAction],
    on_action: Arc<dyn Fn(CtlAction) + Send + Sync>,
    active: &Arc<AtomicBool>,
    session: &Arc<Mutex<Option<String>>>,
    ready_tx: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<()> {
    use zbus::zvariant::{ObjectPath, Value};

    let sender = conn
        .unique_name()
        .ok_or_else(|| anyhow!("no D-Bus unique name"))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let token = format!("wayutils_{}", std::process::id());

    // Listen for key presses before anything is bound so none are missed.
    let activated = zbus::blocking::MessageIterator::for_match_rule(
        signal_rule(PORTAL_SHORTCUTS, "Activated", PORTAL_PATH)?,
        conn,
        None,
    )
    .context("failed to subscribe to portal shortcut signals")?;

    // 1. CreateSession
    let create_token = format!("{token}_create");
    let create_responses = request_responses(conn, &sender, &create_token)?;
    let mut options: HashMap<&str, Value> = HashMap::new();
    options.insert("handle_token", Value::from(create_token.clone()));
    options.insert("session_handle_token", Value::from(format!("{token}_session")));
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(PORTAL_SHORTCUTS),
        "CreateSession",
        &(options,),
    )
    .context("the GlobalShortcuts portal is not available")?;
    let results = wait_response(create_responses)?;
    let session_path = results
        .get("session_handle")
        .and_then(value_to_string)
        .ok_or_else(|| anyhow!("portal returned no session handle"))?;
    if let Ok(mut guard) = session.lock() {
        *guard = Some(session_path.clone());
    }

    // 2. BindShortcuts
    let bind_token = format!("{token}_bind");
    let bind_responses = request_responses(conn, &sender, &bind_token)?;
    let shortcuts: Vec<(String, HashMap<&str, Value>)> = actions
        .iter()
        .map(|action| {
            let mut props: HashMap<&str, Value> = HashMap::new();
            props.insert(
                "description",
                Value::from(format!("Wayutils-Screen: {}", action.name())),
            );
            props.insert(
                "preferred_trigger",
                Value::from(format!("CTRL+SHIFT+{}", action.key())),
            );
            (action.name().to_string(), props)
        })
        .collect();
    let mut bind_options: HashMap<&str, Value> = HashMap::new();
    bind_options.insert("handle_token", Value::from(bind_token));
    let session_obj = ObjectPath::try_from(session_path.as_str())?;
    conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(PORTAL_SHORTCUTS),
        "BindShortcuts",
        &(&session_obj, shortcuts, "", bind_options),
    )
    .context("BindShortcuts failed")?;
    wait_response(bind_responses)?;
    let _ = ready_tx.send(Ok(()));

    // 3. Dispatch key presses until the session is closed.
    for message in activated {
        if !active.load(Ordering::SeqCst) {
            break;
        }
        let Ok(message) = message else { continue };
        let body = message.body();
        let Ok((_session, id, _time, _opts)) = body.deserialize::<(
            zbus::zvariant::OwnedObjectPath,
            String,
            u64,
            HashMap<String, zbus::zvariant::OwnedValue>,
        )>() else {
            continue;
        };
        if let Some(action) = CtlAction::from_name(&id) {
            on_action(action);
        }
    }
    Ok(())
}

fn signal_rule(
    interface: &str,
    member: &str,
    path: &str,
) -> Result<zbus::MatchRule<'static>> {
    Ok(zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(interface.to_owned())?
        .member(member.to_owned())?
        .path(path.to_owned())?
        .build())
}

/// Subscribes to the `Response` of the portal request that will be created
/// with `handle_token = token` (its object path is predictable).
fn request_responses(
    conn: &zbus::blocking::Connection,
    sender: &str,
    token: &str,
) -> Result<zbus::blocking::MessageIterator> {
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    zbus::blocking::MessageIterator::for_match_rule(
        signal_rule("org.freedesktop.portal.Request", "Response", &path)?,
        conn,
        None,
    )
    .context("failed to subscribe to the portal response")
}

fn wait_response(
    mut responses: zbus::blocking::MessageIterator,
) -> Result<HashMap<String, zbus::zvariant::OwnedValue>> {
    let message = responses
        .next()
        .ok_or_else(|| anyhow!("portal closed without answering"))?
        .context("portal response error")?;
    let body = message.body();
    let (code, results): (u32, HashMap<String, zbus::zvariant::OwnedValue>) = body
        .deserialize()
        .context("unexpected portal response")?;
    match code {
        0 => Ok(results),
        1 => bail!("the global shortcuts request was cancelled"),
        _ => bail!("the portal refused the global shortcuts request"),
    }
}

fn value_to_string(value: &zbus::zvariant::OwnedValue) -> Option<String> {
    let inner: &zbus::zvariant::Value = value;
    if let Ok(s) = <&str>::try_from(inner) {
        return Some(s.to_owned());
    }
    if let Ok(p) = zbus::zvariant::ObjectPath::try_from(inner) {
        return Some(p.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_keeps_only_save_pause_quit() {
        assert_eq!(
            actions_for(HotkeyMode::Recording),
            &[CtlAction::Save, CtlAction::Pause, CtlAction::Quit]
        );
    }

    #[test]
    fn capture_binds_every_action_with_its_first_letter() {
        let keys: String = actions_for(HotkeyMode::Capture)
            .iter()
            .map(|a| a.key())
            .collect();
        assert_eq!(keys, "cserpq");
        for a in actions_for(HotkeyMode::Capture) {
            assert!(a.name().starts_with(a.key()));
        }
    }

    #[test]
    fn compositor_combos_are_formatted() {
        assert_eq!(hypr_combo(CtlAction::Copy), "CTRL SHIFT, c");
        assert_eq!(sway_combo(CtlAction::Record), "Ctrl+Shift+r");
    }
}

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
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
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
    backend: Option<&'static str>,
    /// Separate process that releases the keys if this one dies abnormally.
    watchdog: Option<Child>,
}

impl Hotkeys {
    /// True when some backend accepted the hotkeys (so the session has
    /// explicit controls and needn't auto-finish after idling).
    pub fn is_active(&self) -> bool {
        self.backend.is_some()
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        for cleanup in self.cleanups.drain(..) {
            cleanup();
        }
        // Everything is released; the safety net is no longer needed.
        if let Some(mut watchdog) = self.watchdog.take() {
            let _ = watchdog.kill();
            let _ = watchdog.wait();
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
        backend: None,
        watchdog: None,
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

    // Compositor binds outlive this process unless removed, so start the
    // watchdog *before* binding anything.
    if compositor_binds_in_use() {
        hotkeys.watchdog = spawn_watchdog(&exe);
    }

    let (name, result): (&'static str, Result<Cleanup>) =
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            ("Hyprland", bind_hyprland(&exe, actions))
        } else if std::env::var_os("SWAYSOCK").is_some() {
            ("Sway", bind_sway(&exe, actions))
        } else {
            ("the GlobalShortcuts portal", bind_portal(actions, on_action))
        };

    // Printed (not just logged) so a failure is never silent.
    let keys: Vec<String> = actions
        .iter()
        .map(|a| a.key().to_ascii_uppercase().to_string())
        .collect();
    match result {
        Ok(cleanup) => {
            hotkeys.cleanups.push(cleanup);
            hotkeys.backend = Some(name);
            eprintln!(
                "Global hotkeys active via {name}: Ctrl+Shift+{} ({})",
                keys.join("/"),
                actions.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
            );
        }
        Err(err) => {
            eprintln!("Global hotkeys unavailable via {name}: {err:#}");
            crate::record::notify(
                "Wayutils-Screen",
                "Global hotkeys couldn't be registered. Bind \
                 `Wayutils-Screen --ctl copy|save|edit|record|pause|quit` in your compositor config.",
            );
        }
    }
    hotkeys
}

/// The command a compositor key runs. It is wrapped so its output lands in
/// `$XDG_RUNTIME_DIR/wayutils-ctl.log`: when a key "does nothing" that file
/// shows whether the command even ran and what it said.
fn bind_command(exe: &str, action: CtlAction) -> String {
    if exe.contains('\'') || exe.contains('"') {
        return format!("'{exe}' --ctl {}", action.name());
    }
    format!(
        "/bin/sh -c '\"{exe}\" --ctl {} >>\"${{XDG_RUNTIME_DIR:-/tmp}}/wayutils-ctl.log\" 2>&1'",
        action.name()
    )
}

fn compositor_binds_in_use() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() || std::env::var_os("SWAYSOCK").is_some()
}

/// Starts `Wayutils-Screen --hotkey-watchdog <our pid>` in its own process
/// group (so a terminal Ctrl+C doesn't take it down too).
fn spawn_watchdog(exe: &str) -> Option<Child> {
    Command::new(exe)
        .args(["--hotkey-watchdog", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|err| log::warn!("could not start the hotkey watchdog: {err}"))
        .ok()
}

fn process_is_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    // A zombie (exited, not yet reaped) still answers kill(pid, 0).
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat.contains(") Z"),
        Err(_) => false,
    }
}

/// Body of the hidden `--hotkey-watchdog <pid>` mode: wait for the session
/// process to die, then hand the keys back to the desktop.
pub fn run_watchdog(parent: i32) {
    while process_is_alive(parent) {
        thread::sleep(Duration::from_millis(400));
    }
    release_all_binds(true);
}

/// Removes every Wayutils-Screen compositor bind (all modes, all spellings)
/// and optionally reloads the compositor config to restore the user's own
/// binds that were displaced. Safe to call when nothing is bound.
pub fn release_all_binds(reload: bool) {
    let actions = actions_for(HotkeyMode::Capture);
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        hypr_unbind_all(actions);
        if reload {
            let _ = hypr_run(&["reload"]);
        }
    } else if std::env::var_os("SWAYSOCK").is_some() {
        for &action in actions {
            let _ = run_ok("swaymsg", &["unbindsym", &sway_combo(action)]);
        }
        if reload {
            let _ = run_ok("swaymsg", &["reload"]);
        }
    }
}

type Cleanup = Box<dyn FnOnce() + Send>;

// ---------------------------------------------------------------- Hyprland
//
// Hyprland >= 0.55 can run a Lua config, where `hyprctl keyword` is rejected
// and binds must go through `hyprctl eval "hl.bind(...)"`. Older/hyprlang
// setups still use `hyprctl keyword bind`. Both are tried, and the result is
// verified against `hyprctl binds`, so success is never assumed.
//
// Ownership: any existing bind on the same Ctrl+Shift+<key> is removed first
// (so the user's own config can't also fire), ours are added with the
// "bypass app shortcut inhibitors" flag (so apps can't swallow them), and on
// exit the config is reloaded if we displaced any of the user's binds.

const HYPR_CTRL_SHIFT: u32 = 1 | 4; // SHIFT | CTRL

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct HyprBind {
    modmask: u32,
    key: String,
    submap: String,
    arg: String,
}

/// Parses the plain-text output of `hyprctl binds`.
fn parse_hypr_binds(text: &str) -> Vec<HyprBind> {
    let mut binds = Vec::new();
    let mut current: Option<HyprBind> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "bind" {
            if let Some(done) = current.take() {
                binds.push(done);
            }
            current = Some(HyprBind::default());
            continue;
        }
        let Some(bind) = current.as_mut() else { continue };
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim();
            match name.trim() {
                "modmask" => bind.modmask = value.parse().unwrap_or(0),
                "key" => bind.key = value.to_owned(),
                "submap" => bind.submap = value.to_owned(),
                "arg" => bind.arg = value.to_owned(),
                _ => {}
            }
        }
    }
    if let Some(done) = current {
        binds.push(done);
    }
    binds
}

fn hypr_run(args: &[&str]) -> Result<String> {
    let output = Command::new("hyprctl")
        .args(args)
        .output()
        .context("failed to run hyprctl")?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let lowered = format!("{stdout} {stderr}").to_ascii_lowercase();
    let failed = !output.status.success()
        || ["error", "invalid", "unknown", "failed", "rejected"]
            .iter()
            .any(|word| lowered.contains(word));
    if failed {
        bail!("hyprctl {} -> {} {}", args.join(" "), stdout, stderr);
    }
    Ok(stdout)
}

/// `hyprctl binds` as text, judged by exit status only (a user's bind may
/// legitimately contain words like "error").
fn hypr_binds_text() -> Option<String> {
    let output = Command::new("hyprctl").arg("binds").output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn hypr_binds() -> Vec<HyprBind> {
    hypr_binds_text()
        .map(|text| parse_hypr_binds(&text))
        .unwrap_or_default()
}

/// Removes our binds via both the Lua and the hyprlang interface.
fn hypr_unbind_all(actions: &[CtlAction]) {
    for &action in actions {
        let _ = hypr_run(&["eval", &lua_unbind_all(action)]);
        let _ = hypr_run(&[
            "keyword",
            "unbind",
            &format!("CTRL SHIFT, {}", action.key()),
        ]);
    }
}

/// Whether our binds show up in `hyprctl binds`: `Some(true/false)`, or
/// `None` when the output can't tell us (then success is trusted, since the
/// bind commands themselves reported none).
fn registration(actions: &[CtlAction]) -> Option<bool> {
    let text = hypr_binds_text()?;
    if text.trim().is_empty() {
        return None;
    }
    let binds = parse_hypr_binds(&text);
    let mentions = |a: &CtlAction| text.contains(&format!("--ctl {}", a.name()));
    let matches_key = |a: &CtlAction| {
        binds.iter().any(|b| {
            b.submap.is_empty()
                && b.modmask & 0b1111_0101 == HYPR_CTRL_SHIFT
                && b.key.eq_ignore_ascii_case(&a.key().to_string())
        })
    };
    if binds.is_empty() {
        return if actions.iter().all(mentions) { Some(true) } else { None };
    }
    Some(actions.iter().all(|a| mentions(a) || matches_key(a)))
}

fn lua_str(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn lua_unbind_all(action: CtlAction) -> String {
    let upper = action.key().to_ascii_uppercase();
    let lower = action.key();
    format!(
        "hl.unbind(\"CTRL + SHIFT + {upper}\"); hl.unbind(\"CTRL + SHIFT + {lower}\"); \
         hl.unbind(\"SHIFT + CTRL + {upper}\"); hl.unbind(\"SHIFT + CTRL + {lower}\")"
    )
}

/// Registers one action through the Lua API, trying the "ignore shortcut
/// inhibitors" flag under both names the docs use, then without it.
fn lua_bind(exe: &str, action: CtlAction) -> Result<()> {
    let command = lua_str(&bind_command(exe, action));
    let key = action.key().to_ascii_uppercase();
    let mut last_err = None;
    for flags in ["{ dont_inhibit = true }", "{ bypass = true }", "{}"] {
        let code = format!(
            "{}; hl.bind(\"CTRL + SHIFT + {key}\", hl.dsp.exec_cmd(\"{command}\"), {flags})",
            lua_unbind_all(action)
        );
        match hypr_run(&["eval", &code]) {
            Ok(_) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("hyprctl eval failed")))
}

/// hyprlang path: `bindp` ignores shortcut inhibitors.
fn keyword_bind(exe: &str, action: CtlAction) -> Result<()> {
    let combo = format!("CTRL SHIFT, {}", action.key());
    let _ = hypr_run(&["keyword", "unbind", &combo]);
    let spec = format!("{combo}, exec, {}", bind_command(exe, action));
    hypr_run(&["keyword", "bindp", &spec])
        .or_else(|_| hypr_run(&["keyword", "bind", &spec]))
        .map(|_| ())
}

fn bind_hyprland(exe: &str, actions: &'static [CtlAction]) -> Result<Cleanup> {
    // Remember whether we are about to displace the user's own binds.
    let displaced = hypr_binds().iter().any(|b| {
        b.submap.is_empty()
            && b.modmask & 0b1111_0101 == HYPR_CTRL_SHIFT
            && actions
                .iter()
                .any(|a| b.key.eq_ignore_ascii_case(&a.key().to_string()))
            && !b.arg.contains("--ctl ")
    });
    let restore = move || {
        hypr_unbind_all(actions);
        if displaced {
            let _ = hypr_run(&["reload"]); // puts the user's own binds back
        }
    };

    let mut notes: Vec<String> = Vec::new();

    // 1. Lua config (Hyprland >= 0.55).
    match actions.iter().try_for_each(|&a| lua_bind(exe, a)) {
        Ok(()) if registration(actions) != Some(false) => return Ok(Box::new(restore)),
        Ok(()) => notes.push("lua: binds not visible in `hyprctl binds`".into()),
        Err(err) => notes.push(format!("lua: {err:#}")),
    }
    hypr_unbind_all(actions); // clear any partial result before retrying

    // 2. Classic hyprlang config.
    match actions.iter().try_for_each(|&a| keyword_bind(exe, a)) {
        Ok(()) if registration(actions) != Some(false) => return Ok(Box::new(restore)),
        Ok(()) => notes.push("keyword: binds not visible in `hyprctl binds`".into()),
        Err(err) => notes.push(format!("keyword: {err:#}")),
    }

    // Never leave half-registered binds behind (they would hijack the keys
    // after this process exits).
    restore();
    bail!("{}", notes.join("; "))
}

// -------------------------------------------------------------------- Sway

fn sway_combo(action: CtlAction) -> String {
    format!("Ctrl+Shift+{}", action.key())
}

fn bind_sway(exe: &str, actions: &'static [CtlAction]) -> Result<Cleanup> {
    for &action in actions {
        let command = bind_command(exe, action);
        let combo = sway_combo(action);
        // --inhibited: still fires while an app holds a shortcut inhibitor.
        run_ok("swaymsg", &["bindsym", "--inhibited", &combo, "exec", &command])
            .or_else(|_| run_ok("swaymsg", &["bindsym", &combo, "exec", &command]))?;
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
        assert_eq!(sway_combo(CtlAction::Record), "Ctrl+Shift+r");
    }

    #[test]
    fn parses_hyprctl_binds_text() {
        let text = "bind\n\tlocked: false\n\tmodmask: 5\n\tsubmap: \n\tkey: C\n\tkeycode: 0\n\
                    \tdispatcher: exec\n\targ: kitty --class a:b\n\nbind\n\tmodmask: 64\n\tsubmap: \n\
                    \tkey: Q\n\targ: \n";
        let binds = parse_hypr_binds(text);
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].modmask, HYPR_CTRL_SHIFT);
        assert_eq!(binds[0].key, "C");
        assert_eq!(binds[0].arg, "kitty --class a:b");
        assert_eq!(binds[1].modmask, 64);
    }

    #[test]
    fn lua_strings_are_escaped_and_unbind_covers_both_cases() {
        assert_eq!(lua_str(r#"a"b\c"#), r#"a\"b\\c"#);
        let code = lua_unbind_all(CtlAction::Copy);
        assert!(code.contains("CTRL + SHIFT + C") && code.contains("CTRL + SHIFT + c"));
    }
}

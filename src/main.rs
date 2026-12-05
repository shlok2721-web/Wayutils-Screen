mod capture;
mod cli;
mod config;
mod constants;
mod ctl;
mod editor;
mod hotkeys;
mod idle_finish;
mod opencv_compat;
mod output;
mod overlay;
mod record;
mod region_overlay;
mod session;
mod stitch;
mod types;

use anyhow::Result;

use crate::cli::Args;
use crate::config::Config;

/// Program entrypoint.
fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse_args();
    let config = Config::load();

    if let Some(parent) = args.hotkey_watchdog {
        hotkeys::run_watchdog(parent);
        return Ok(());
    }

    if let Some(action) = args.ctl {
        // No session listening means a stale compositor bind is still
        // hijacking the keys (e.g. after a crash): release them.
        if let Err(err) = ctl::send(action) {
            eprintln!("--ctl {}: {err:#}", action.name());
            hotkeys::release_all_binds(true);
            record::notify(
                "Wayutils-Screen",
                "No capture is running - its leftover hotkeys have been released.",
            );
            return Err(err);
        }
        eprintln!("--ctl {}: sent", action.name());
        return Ok(());
    }

    if args.edit {
        let target = match args.edit_target() {
            Some(path) => path,
            // `--edit` with no explicit path: edit the most recently taken
            // screenshot instead of falling through to a brand new capture.
            None => output::latest_screenshot_path(config.image_dir.as_deref())?,
        };
        return editor::run(&target);
    }

    if args.record {
        return record::run(&args, &config);
    }

    session::run(args, config)
}

#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(
    clippy::cargo_common_metadata,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::multiple_crate_versions,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_pass_by_value,
    clippy::option_if_let_else,
    clippy::significant_drop_tightening,
    clippy::struct_excessive_bools,
    clippy::suboptimal_flops,
    clippy::too_many_lines,
    clippy::use_self
)]
mod app_misc;
mod backend;
mod config;
mod graphics;
mod gui;
mod ipc;
mod overlays;
mod shaders;
mod state;
mod subsystem;
pub mod system;
mod test;
mod windowing;

use std::{
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use clap::Parser;
use libc::{SIGINT, SIGTERM, SIGUSR1};
use signal_hook::iterator::Signals;
use sysinfo::Pid;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
use wgui::{font_config::WguiFontConfig, globals::WguiGlobals};

use crate::{config::load_general_config, subsystem::dbus::DbusConnector};
use wlx_common::{
    XrBackend,
    config::GeneralConfig,
    config_io::{self, get_config_file_path},
    locale::WayVRLangProvider,
    palette::load_palette,
};

pub static FRAME_COUNTER: AtomicUsize = AtomicUsize::new(0);
pub static RUNNING: AtomicBool = AtomicBool::new(true);
pub static RESTART: AtomicBool = AtomicBool::new(false);
pub static KEYMAP_CHANGE: AtomicBool = AtomicBool::new(false);

/// The lightweight desktop overlay for OpenVR and OpenXR
#[derive(Default, Parser, Debug)]
#[command(about, long_about = None)]
#[command(version = get_version())]
struct Args {
    #[cfg(feature = "openvr")]
    /// Force OpenVR backend
    #[arg(long)]
    openvr: bool,

    #[cfg(feature = "openxr")]
    /// Force OpenXR backend
    #[arg(long)]
    openxr: bool,

    /// Show the working set of overlay on startup. Also skips tutorial.
    #[arg(long)]
    show: bool,

    /// Wait for a runtime to be available instead of exiting
    #[arg(long)]
    wait: bool,

    /// Do not use SteamVR manifest
    #[arg(long)]
    skip_manifest: bool,

    /// Replace running WayVR instance
    #[arg(long)]
    replace: bool,

    /// Allow multiple running instances of WayVR (things may break!)
    #[arg(long)]
    multi: bool,

    /// Disable desktop access altogether.
    #[arg(long)]
    headless: bool,

    /// Start a XDG desktop session, for when you want WayVR to be your main desktop. Implies --headless.
    #[arg(long)]
    session: bool,

    /// Do not auto-start registered apps
    #[arg(long)]
    no_autostart: bool,

    /// Path to write logs to
    #[arg(short, long, value_name = "FILE_PATH")]
    log_to: Option<String>,

    /// Disable audio output
    #[arg(long)]
    no_audio: bool,

    /// Captre keyboard and mouse input on startup (like Super+Z)
    #[arg(long)]
    capture_input: bool,
}

fn load_config() -> GeneralConfig {
    let config_root_path = config_io::ConfigRoot::Generic.ensure_dir();
    log::info!("Config root path: {}", config_root_path.display());
    load_general_config()
}

fn init_run_params(no_audio: bool, session: bool, capture_input: bool) -> backend::RunParams {
    let assets = Box::new(gui::asset::GuiAsset {});
    let config = load_config();
    let lang_provider = WayVRLangProvider::from_config(&config);
    let theme_path = config.theme_path.clone();

    let wgui_globals = WguiGlobals::new(
        assets,
        &lang_provider,
        &WguiFontConfig::default(),
        get_config_file_path(&theme_path),
        load_palette(&config.color_palette),
    )
    .expect("Failed to init Globals, can't proceed");

    backend::RunParams {
        wgui_globals,
        config,
        no_audio,
        session,
        capture_input,
    }
}

#[must_use]
pub fn get_version() -> String {
    format!(
        "{}{}",
        git_version::git_version!(
            args = ["--tags", "--always", "--abbrev=8", "--dirty=.dirty"],
            fallback = concat!(env!("CARGO_PKG_VERSION"), "-unknown"),
        ),
        if std::env::var("APPDIR").is_ok() {
            " (AppImage)"
        } else {
            ""
        }
    )
}

#[must_use]
pub fn get_version_string() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), get_version())
}

#[allow(clippy::unnecessary_wraps)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = if std::env::args().skip(1).any(|a| !a.is_empty()) {
        Args::parse()
    } else {
        Args::default()
    };

    if !args.multi && !ensure_single_instance(args.replace) {
        println!("Looks like WayVR is already running.");
        println!("Use --replace and I will terminate it for you.");
        return Ok(());
    }

    logging_init(&mut args);

    log::info!("Welcome to {}!", get_version_string());
    log::info!("It is {}.", chrono::Local::now().format("%c"));

    #[cfg(feature = "openvr")]
    if args.skip_manifest {
        crate::backend::openvr::openvr_uninstall();
        return Ok(());
    }

    setup_signal_hooks()?;

    let mut used_backend = None;
    auto_run(&args, &mut used_backend);

    if RESTART.load(Ordering::Relaxed) {
        log::warn!("Restarting...");
        let exe = std::env::current_exe()?;
        let _ = Command::new(exe)
            .args(restart_args(&args, used_backend))
            .spawn();
    }

    Ok(())
}

#[allow(unused_mut, clippy::similar_names)]
fn auto_run(args: &Args, out_backend: &mut Option<XrBackend>) {
    let mut tried_xr = false;
    let mut tried_vr = false;

    loop {
        #[cfg(feature = "openxr")]
        if !args_get_openvr(args) {
            use crate::backend::{BackendError, openxr::openxr_run};
            tried_xr = true;
            match openxr_run(
                args,
                init_run_params(args.no_audio, args.session, args.capture_input),
            ) {
                Ok(()) => {
                    out_backend.replace(XrBackend::OpenXR);
                    return;
                }
                Err(BackendError::NotSupported) => (),
                Err(e) => {
                    out_backend.replace(XrBackend::OpenXR);
                    log::error!("{e:?}");
                    return;
                }
            }
        }

        #[cfg(feature = "openvr")]
        if !args_get_openxr(args) {
            use crate::backend::{BackendError, openvr::openvr_run};
            tried_vr = true;
            match openvr_run(
                args,
                init_run_params(args.no_audio, args.session, args.capture_input),
            ) {
                Ok(()) => {
                    out_backend.replace(XrBackend::OpenVR);
                    return;
                }
                Err(BackendError::NotSupported) => (),
                Err(e) => {
                    out_backend.replace(XrBackend::OpenVR);
                    log::error!("{e:?}");
                    return;
                }
            }
        }

        if args.wait {
            // wait 5s unless we get signaled
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if !RUNNING.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        } else {
            break;
        }
    }

    log::error!("No more backends to try");

    let instructions_key = match (tried_xr, tried_vr) {
        (true, true) => "NOTIFICATION.NOT_RUNNING_XR_VR",
        (false, true) => "NOTIFICATION.NOT_RUNNING_VR",
        (true, false) => "NOTIFICATION.NOT_RUNNING_XR",
        _ => "NOTIFICATION.INVALID_ARGS",
    };

    let run_params = init_run_params(args.no_audio, args.session, args.capture_input);

    let instructions_str = run_params.wgui_globals.i18n().translate(instructions_key);

    let instructions_title = run_params
        .wgui_globals
        .i18n()
        .translate("NOTIFICATION.COUD_NOT_CONNECT_TO_VR_RUNTIME");

    let instructions = format!("{instructions_title}\n{instructions_str}");

    let _ = DbusConnector::default().notify_send("WayVR", &instructions, 1, 30000, 0, false);

    #[cfg(not(any(feature = "openvr", feature = "openxr")))]
    compile_error!("No VR support! Enable either openvr or openxr features!");
}

#[allow(dead_code, unused_variables)]
const fn args_get_openvr(args: &Args) -> bool {
    #[cfg(feature = "openvr")]
    let ret = args.openvr;

    #[cfg(not(feature = "openvr"))]
    let ret = false;

    ret
}

#[allow(dead_code, unused_variables)]
const fn args_get_openxr(args: &Args) -> bool {
    #[cfg(feature = "openxr")]
    let ret = args.openxr;

    #[cfg(not(feature = "openxr"))]
    let ret = false;

    ret
}

fn restart_args(args: &Args, backend: Option<XrBackend>) -> Vec<&'static str> {
    let mut flags = vec!["--replace", "--show"];

    match backend {
        Some(XrBackend::OpenXR) => flags.push("--openxr"),
        Some(XrBackend::OpenVR) => flags.push("--openvr"),
        None => {}
    }

    if args.headless {
        flags.push("--headless");
    }
    if args.session {
        flags.push("--session");
    }
    if args.skip_manifest {
        flags.push("--skip-manifest");
    }
    if args.no_autostart {
        flags.push("--no-autostart");
    }
    if args.no_audio {
        flags.push("--no-audio");
    }
    if args.capture_input {
        flags.push("--capture-input");
    }

    flags
}

#[allow(clippy::single_match_else)]
fn setup_signal_hooks() -> anyhow::Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGUSR1])?;

    std::thread::spawn(move || {
        for signal in signals.forever() {
            match signal {
                SIGUSR1 => {
                    log::info!("SIGUSR1 received (keymap changed)");
                    KEYMAP_CHANGE.store(true, Ordering::Relaxed);
                }
                _ => {
                    RUNNING.store(false, Ordering::Relaxed);
                    break;
                }
            }
        }
    });
    Ok(())
}

fn logging_init(args: &mut Args) {
    let log_file_path = args
        .log_to
        .take()
        .or_else(|| std::env::var("WAYVR_LOGFILE").ok())
        .unwrap_or_else(|| String::from("/tmp/wayvr.log"));

    let file_writer = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_file_path)
    {
        Ok(file) => {
            println!("Logging to {log_file_path}");
            Some(file)
        }
        Err(e) => {
            println!("Failed to open log file (path: {e:?}): {log_file_path}");
            None
        }
    };

    let registry = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .pretty()
                .with_writer(std::io::stderr),
        )
        .with(
            /* read RUST_LOG env var */
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy()
                .add_directive("symphonia_core::probe=warn".parse().unwrap())
                .add_directive("symphonia_bundle_mp3=warn".parse().unwrap())
                .add_directive("zbus=warn".parse().unwrap())
                .add_directive("usvg=error".parse().unwrap())
                .add_directive("resvg=error".parse().unwrap())
                .add_directive("cosmic_text=warn".parse().unwrap())
                .add_directive("wlx_capture::wayland=info".parse().unwrap())
                .add_directive("smithay=debug".parse().unwrap()), /* GLES render spam */
        );

    if let Some(writer) = file_writer {
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_file(true)
                    .with_line_number(true)
                    .with_writer(writer)
                    .with_ansi(false),
            )
            .init();
    } else {
        registry.init();
    }

    log_panics::init();
}

fn ensure_single_instance(replace: bool) -> bool {
    let mut path =
        std::env::var("XDG_RUNTIME_DIR").map_or_else(|_| PathBuf::from("/tmp"), PathBuf::from);
    path.push("wayvr.pid");

    if path.exists() {
        // load contents
        if let Ok(pid_str) = std::fs::read_to_string(&path)
            && let Ok(pid) = pid_str.trim().parse::<u32>()
        {
            let mut system = sysinfo::System::new();
            system.refresh_processes(
                sysinfo::ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
                false,
            );
            if let Some(proc) = system.process(sysinfo::Pid::from_u32(pid)) {
                if replace {
                    proc.kill_with(sysinfo::Signal::Term);
                    proc.wait();
                } else {
                    return false;
                }
            }
        }
    }

    let pid = std::process::id().to_string();
    std::fs::write(path, pid).unwrap();

    true
}

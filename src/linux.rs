//! Linux backend for Snowdrift.
//!
//! Prefers native Wayland (`zwlr_layer_shell_v1` with an empty click-through
//! `wl_region` input mask) when running under Wayland compositors that support it
//! (Sway, Hyprland, KDE Plasma 6, River, Wayfire, Niri, etc.). Automatically falls
//! back to X11 / XWayland when `zwlr_layer_shell_v1` is absent (e.g. GNOME/Mutter)
//! or when running in an X11 session.

mod compositor;
mod shm;
mod wayland;
mod x11;

use std::env;

use snowdrift::simulation::Snowfall;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    Wayland,
    X11,
}

#[derive(Clone)]
pub struct LinuxConfig {
    pub snowfall: Snowfall,
    pub accumulate: bool,
    pub melt: bool,
    pub snow_on_windows: bool,
    pub backend: BackendChoice,
}

impl Default for LinuxConfig {
    fn default() -> Self {
        Self {
            snowfall: Snowfall::Steady,
            accumulate: true,
            melt: true,
            snow_on_windows: true,
            backend: BackendChoice::Auto,
        }
    }
}

pub fn run() {
    println!("Snowdrift {} (Linux)", env!("CARGO_PKG_VERSION"));
    let Some(config) = parse_args() else {
        return;
    };

    let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some() || env::var_os("WAYLAND_SOCKET").is_some();

    if config.backend == BackendChoice::Wayland || (config.backend == BackendChoice::Auto && has_wayland) {
        match wayland::try_run(&config) {
            Ok(()) => return,
            Err(wayland::FallbackReason::NoLayerShell) => {
                if config.backend == BackendChoice::Wayland {
                    eprintln!("Wayland compositor does not support zwlr_layer_shell_v1 (e.g. GNOME/Mutter).");
                    eprintln!("Run without --backend=wayland to fall back to XWayland automatically.");
                    return;
                }
                println!("Wayland compositor does not support wlr-layer-shell (e.g. GNOME); falling back to X11/XWayland...");
            }
            Err(wayland::FallbackReason::NotWayland(err)) => {
                if config.backend == BackendChoice::Wayland {
                    eprintln!("Failed to connect to Wayland: {err}");
                    return;
                }
                eprintln!("Wayland connection unavailable ({err}); falling back to X11...");
            }
            Err(wayland::FallbackReason::Fatal(err)) => {
                if config.backend == BackendChoice::Wayland {
                    eprintln!("Wayland backend stopped: {err}");
                    return;
                }
                eprintln!("Wayland overlay error ({err}); falling back to X11...");
            }
        }
    }

    x11::run(&config);
}

fn parse_args() -> Option<LinuxConfig> {
    let mut cfg = LinuxConfig::default();
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return None;
            }
            "--light" => cfg.snowfall = Snowfall::Light,
            "--steady" => cfg.snowfall = Snowfall::Steady,
            "--heavy" => cfg.snowfall = Snowfall::Heavy,
            "--variable" => cfg.snowfall = Snowfall::Variable,
            "--blizzard" => cfg.snowfall = Snowfall::Blizzard,
            "--no-accumulate" => cfg.accumulate = false,
            "--no-melt" => cfg.melt = false,
            "--no-windows" => cfg.snow_on_windows = false,
            "--backend=auto" => cfg.backend = BackendChoice::Auto,
            "--backend=wayland" | "--wayland" => cfg.backend = BackendChoice::Wayland,
            "--backend=x11" | "--x11" => cfg.backend = BackendChoice::X11,
            other => {
                eprintln!("Unknown option: {other}");
                print_help();
                return None;
            }
        }
    }
    Some(cfg)
}

fn print_help() {
    println!(
        "\
Usage: Snowdrift [OPTIONS]

Options:
  --light               Light snowfall
  --steady              Steady snowfall (default)
  --heavy               Heavy snowfall
  --variable            Variable snowfall intensity
  --blizzard            Blizzard mode
  --no-accumulate       Do not accumulate snowdrifts
  --no-melt             Disable gradual snow melting
  --no-windows          Do not collect snow on top of open windows
  --backend=auto        Prefer native Wayland layer-shell, fallback to X11 (default)
  --backend=wayland     Require native Wayland (zwlr_layer_shell_v1)
  --backend=x11         Force X11 / XWayland backend
  -h, --help            Print this help message"
    );
}

//! Compositor backends: one module per compositor family plus auto-detection.

pub mod gnome;
pub mod hyprland;
pub mod i3ipc;
pub mod kwin;
pub mod niri;
pub mod registry;
pub mod x11;

use crate::backend_api::Backend;

pub use registry::{BACKEND_NAMES, candidates};

/// Connect to the first available compositor backend matching `choice`.
///
/// Returns `(Some(backend), reasons)` on success, or `(None, reasons)` where `reasons`
/// lists human-readable errors from candidates that failed to connect.
pub fn connect(choice: &str, runtime_dir: &str) -> (Option<Box<dyn Backend>>, Vec<String>) {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let order = candidates(choice, desktop.as_deref());
    let mut reasons = Vec::new();

    for name in order {
        let result: Result<Option<Box<dyn Backend>>, String> = match name.as_str() {
            "hyprland" => hyprland::Hyprland::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "niri" => niri::Niri::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "sway" => i3ipc::Sway::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "i3" => i3ipc::I3::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "kwin" => kwin::KWin::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "gnome" => gnome::Gnome::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            "x11" => x11::X11::connect_new(runtime_dir)
                .map(|opt| opt.map(|b| Box::new(b) as Box<dyn Backend>)),
            other => Err(format!("unknown backend '{other}'")),
        };

        match result {
            Ok(Some(backend)) => return (Some(backend), reasons),
            Ok(None) => {}
            Err(e) => reasons.push(format!("{name}: {e}")),
        }
    }

    (None, reasons)
}

/// Remove any compositor-side state left behind by a killed daemon instance.
pub fn clean_up(runtime_dir: &str) {
    kwin::KWin::clean_up(runtime_dir);
}

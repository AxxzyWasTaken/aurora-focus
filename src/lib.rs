//! Core scheduling engine library for `aurora-focus`.

pub mod apps;
pub mod audio;
pub mod backend_api;
pub mod cgroups;
pub mod controller;
pub mod dbus;
pub mod enforcer;
pub mod epoll_loop;
pub mod load;
pub mod procfs;
pub mod topology;

pub mod backends {
    pub mod gnome;
    pub mod hyprland;
    pub mod i3ipc;
    pub mod kwin;
    pub mod niri;
    pub mod registry;
    pub mod x11;
}

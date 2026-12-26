//! Core scheduling engine, compositor backends, and event-loop daemon for `aurora-focus`.

pub mod apps;
pub mod audio;
pub mod backend_api;
pub mod backends;
pub mod cgroups;
pub mod controller;
pub mod daemon;
pub mod dbus;
pub mod enforcer;
pub mod epoll_loop;
pub mod load;
pub mod procfs;
pub mod topology;

//! Systemd app-unit classification and user `app.slice` cgroup v2 access.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Decode systemd `\xHH` escapes in a unit name.
pub fn unescape_unit(name: &str) -> String {
    unescape_unit_cow(name).into_owned()
}

fn unescape_unit_cow(name: &str) -> Cow<'_, str> {
    let bytes = name.as_bytes();
    let mut i = 0;
    let mut first_escape = None;
    while i + 3 < bytes.len() {
        if bytes[i] == b'\\'
            && bytes[i + 1] == b'x'
            && hex_val(bytes[i + 2]).is_some()
            && hex_val(bytes[i + 3]).is_some()
        {
            first_escape = Some(i);
            break;
        }
        i += 1;
    }
    let Some(start) = first_escape else {
        return Cow::Borrowed(name);
    };

    let mut out = String::with_capacity(name.len());
    out.push_str(&name[..start]);
    i = start;
    while i < bytes.len() {
        if i + 3 < bytes.len()
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'x'
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 2]), hex_val(bytes[i + 3]))
        {
            out.push(((hi << 4) | lo) as char);
            i += 4;
            continue;
        }
        // Advance by one UTF-8 character.
        let ch = name[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Known app sub-slices under `app.slice`.
///
/// `app-app\x2d*`: where systemd puts templated app units (`app-x@y.service`).
fn is_app_slice(name: &str) -> bool {
    name == "app-graphical.slice"
        || name.starts_with("app-dbus\\x2d")
        || name.starts_with("app-app\\x2d")
}

/// Strip `^(?:app-|dbus-:[0-9.]+-)` prefix.
fn strip_app_prefix(plain: &str) -> Option<&str> {
    if let Some(rest) = plain.strip_prefix("app-") {
        return Some(rest);
    }
    let after_dbus = plain.strip_prefix("dbus-:")?;
    let bytes = after_dbus.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    if i > 0 && bytes.get(i) == Some(&b'-') {
        Some(&after_dbus[i + 1..])
    } else {
        None
    }
}

/// Returns `true` if `s` matches `^[0-9a-f]+\.(?:scope|service)$` (ASCII case-insensitive).
fn is_hex_unit_suffix(s: &str) -> bool {
    let Some(stem) = strip_suffix_ignore_ascii_case(s, ".scope")
        .or_else(|| strip_suffix_ignore_ascii_case(s, ".service"))
    else {
        return false;
    };
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let len = prefix.len();
    if s.len() >= len && s.as_bytes()[..len].eq_ignore_ascii_case(prefix.as_bytes()) {
        Some(&s[len..])
    } else {
        None
    }
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let len = suffix.len();
    if s.len() >= len && s.as_bytes()[s.len() - len..].eq_ignore_ascii_case(suffix.as_bytes()) {
        Some(&s[..s.len() - len])
    } else {
        None
    }
}

/// Strip the leading desktop name that uwsm, GNOME, niri, and others put in front of the app's,
/// except when it is the name of the app itself (`app-niri-1234.scope`, `gnome-shell`, etc.).
fn strip_desktop_prefix(s: &str) -> &str {
    const SIMPLE_DESKTOPS: &[&str] = &["hyprland-", "sway-", "niri-", "i3-", "kde-", "xfce-"];

    for desktop in SIMPLE_DESKTOPS {
        if let Some(rest) = strip_prefix_ignore_ascii_case(s, desktop) {
            return if is_hex_unit_suffix(rest) { s } else { rest };
        }
    }

    if let Some(rest) = strip_prefix_ignore_ascii_case(s, "gnome-") {
        const GNOME_KEEP: &[&str] = &["shell", "session", "settings", "keyring"];
        if GNOME_KEEP
            .iter()
            .any(|k| strip_prefix_ignore_ascii_case(rest, k).is_some())
        {
            return s;
        }
        return if is_hex_unit_suffix(rest) { s } else { rest };
    }

    s
}

/// Returns `true` if `s` starts with `prefix` (already lowercase) followed by `-`, `@`, or `.`.
#[inline]
fn starts_with_boundary(lower: &str, prefix: &str) -> bool {
    lower
        .strip_prefix(prefix)
        .and_then(|rest| rest.as_bytes().first())
        .is_some_and(|&b| matches!(b, b'-' | b'@' | b'.'))
}

/// Compositors, panels, daemons: capping these would slow down the desktop itself.
fn is_never_touched(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let line = lower.split('\n').next().unwrap_or("");

    const PLAIN_PREFIXES: &[&str] = &[
        "omarchy-",
        "aurora-",
        "hypr",
        "start-hyprland",
        "waybar",
        "quickshell",
        "uwsm",
        "wayland-",
        "pipewire",
        "wireplumber",
        "speakerguardd",
        "xdg-",
        "polkit",
        "gnome-keyring",
        "fcitx5",
        "mako",
        "swayosd",
        "dbus-broker",
        "org.freedesktop.",
        "org.a11y.",
        "gnome-shell",
        "gnome-session",
        "gnome-settings",
        "gsd-",
        "csd-",
        "xfce4-panel",
        "xfce4-session",
        "xfce4-notifyd",
        "xfsettingsd",
    ];
    if PLAIN_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }

    if line.contains(".portal.") || line.contains("xdg-desktop-portal") {
        return true;
    }

    let kde_rest = lower.strip_prefix("org.kde.").unwrap_or(&lower);
    const KDE_PREFIXES: &[&str] = &[
        "kwin",
        "plasmashell",
        "plasma-session",
        "plasma_session",
        "kded",
        "krunner",
        "ksmserver",
        "kglobalaccel",
        "kaccess",
        "polkit-kde",
        "xembedsniproxy",
        "xwaylandvideobridge",
    ];
    if KDE_PREFIXES.iter().any(|p| kde_rest.starts_with(p)) {
        return true;
    }

    if let Some(gnome_rest) = lower.strip_prefix("org.gnome.")
        && ["shell", "settingsdaemon", "mutter"]
            .iter()
            .any(|p| starts_with_boundary(gnome_rest, p))
    {
        return true;
    }

    const BOUNDARY_NAMES: &[&str] = &[
        "sway",
        "swaybar",
        "swaybg",
        "swayidle",
        "swaylock",
        "swaync",
        "swaync-client",
        "swaynag",
        "niri",
        "i3",
        "i3bar",
        "i3blocks",
        "i3status",
        "i3status-rs",
        "i3lock",
        "mutter",
        "muffin",
        "cinnamon",
        "marco",
        "mate-panel",
        "mate-session",
        "metacity",
        "compiz",
        "xfwm4",
        "xfdesktop",
        "lxqt-panel",
        "openbox",
        "bspwm",
        "sxhkd",
        "awesome",
        "picom",
        "polybar",
        "eww",
        "ags",
        "dunst",
        "ibus-daemon",
        "xwayland",
        "xwayland-satellite",
        "pulseaudio",
        "nm-applet",
        "blueman-applet",
    ];
    BOUNDARY_NAMES
        .iter()
        .any(|p| starts_with_boundary(&lower, p))
}

/// Returns `true` if a unit directory name is a steerable application unit.
pub fn is_app_unit(name: &str) -> bool {
    if !name.ends_with(".scope") && !name.ends_with(".service") {
        return false;
    }
    let plain = unescape_unit_cow(name);
    let Some(after_prefix) = strip_app_prefix(&plain) else {
        return false;
    };
    let candidate = strip_desktop_prefix(after_prefix);
    !is_never_touched(candidate)
}

/// Map a cgroup path relative to `app.slice` to its app unit, or `None`.
///
/// Sub-cgroups of a delegated unit map to the unit. Slices other than the known
/// app slices are somebody else's resource policy and are left alone.
pub fn app_unit(path: &str) -> Option<&str> {
    let trimmed = path.trim_matches('/');
    let mut start = 0;
    loop {
        let end = match trimmed[start..].find('/') {
            Some(off) => start + off,
            None => trimmed.len(),
        };
        let part = &trimmed[start..end];
        if part.ends_with(".slice") {
            if !is_app_slice(part) {
                return None;
            }
        } else if is_app_unit(part) {
            return Some(&trimmed[..end]);
        } else {
            return None;
        }
        if end == trimmed.len() {
            return None;
        }
        start = end + 1;
    }
}

/// Low-level cgroup filesystem operations used by [`crate::enforcer::Enforcer`].
///
/// Implemented by [`Cgroups`] with zero dynamic dispatch overhead; tests can
/// wrap [`Cgroups`] to inject races, failures, or write tracing.
pub trait CgroupOps {
    fn ident(&self, rel: &str) -> Option<u64>;
    fn read(&self, rel: &str, knob: &str) -> Option<String>;
    fn write(&self, rel: &str, knob: &str, value: &str) -> io::Result<()>;
    fn units(&self, slices: bool) -> Vec<String>;
}

/// The user's `app.slice` cgroup subtree.
#[derive(Debug, Clone)]
pub struct Cgroups {
    root: PathBuf,
    prefix: String,
}

impl Cgroups {
    pub fn new(root: impl Into<PathBuf>, prefix: impl AsRef<str>) -> Self {
        let mut p = prefix.as_ref().trim_end_matches('/').to_owned();
        p.push('/');
        Self {
            root: root.into(),
            prefix: p,
        }
    }

    pub fn for_user(uid: u32) -> Self {
        let rel = format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
        let root = format!("/sys/fs/cgroup{rel}");
        Self::new(root, rel)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Map a full cgroup v2 path (from `/proc/<pid>/cgroup`) to a steerable app unit.
    pub fn unit_of<'a>(&self, cgroup: &'a str) -> Option<&'a str> {
        let rel = cgroup.strip_prefix(&self.prefix)?;
        app_unit(rel)
    }

    fn unit_path(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }

    fn knob_path(&self, rel: &str, knob: &str) -> PathBuf {
        if rel.is_empty() {
            self.root.join(knob)
        } else {
            let mut p = PathBuf::with_capacity(self.root.as_os_str().len() + rel.len() + knob.len() + 2);
            p.push(&self.root);
            p.push(rel);
            p.push(knob);
            p
        }
    }

    /// Return the cgroup directory inode, or `None` if it does not exist.
    pub fn ident(&self, rel: &str) -> Option<u64> {
        fs::metadata(self.unit_path(rel)).ok().map(|m| m.ino())
    }

    /// Return `true` if `rel` exists under `app.slice`.
    pub fn exists(&self, rel: &str) -> bool {
        self.unit_path(rel).exists()
    }

    /// Return `true` if the unit directory exists (same check as `ident(rel).is_some()`).
    pub fn unit_exists(&self, rel: &str) -> bool {
        self.ident(rel).is_some()
    }

    /// Return `true` if `app.slice` exposes `cpu.uclamp.max` (`CONFIG_UCLAMP_TASK_GROUP`).
    pub fn has_uclamp_max(&self) -> bool {
        self.root.join("cpu.uclamp.max").exists()
    }

    /// Read a small cgroup knob file into a stack buffer (falling back to heap only if > 512 B)
    /// and return the trimmed contents.
    pub fn read(&self, rel: &str, knob: &str) -> Option<String> {
        let mut file = File::open(self.knob_path(rel, knob)).ok()?;
        let mut stack = [0u8; 512];
        let mut filled = 0usize;
        loop {
            match file.read(&mut stack[filled..]) {
                Ok(0) => {
                    let s = std::str::from_utf8(&stack[..filled]).ok()?;
                    return Some(s.trim().to_owned());
                }
                Ok(n) => {
                    filled += n;
                    if filled == stack.len() {
                        let mut buf = Vec::with_capacity(1024);
                        buf.extend_from_slice(&stack);
                        file.read_to_end(&mut buf).ok()?;
                        let s = std::str::from_utf8(&buf).ok()?;
                        return Some(s.trim().to_owned());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    /// Write `value` directly to `root/rel/knob`.
    pub fn write(&self, rel: &str, knob: &str, value: &str) -> io::Result<()> {
        let mut file = File::create(self.knob_path(rel, knob))?;
        file.write_all(value.as_bytes())
    }

    /// Read `usage_usec` from `cpu.stat` using a stack buffer with zero heap allocations
    /// in the common case.
    pub fn cpu_usage_us(&self, rel: &str) -> Option<u64> {
        let mut file = File::open(self.knob_path(rel, "cpu.stat")).ok()?;
        let mut stack = [0u8; 512];
        let mut filled = 0usize;
        loop {
            match file.read(&mut stack[filled..]) {
                Ok(0) => return parse_usage_usec(&stack[..filled], true),
                Ok(n) => {
                    filled += n;
                    if let Some(v) = parse_usage_usec(&stack[..filled], false) {
                        return Some(v);
                    }
                    if filled == stack.len() {
                        let mut buf = Vec::with_capacity(1024);
                        buf.extend_from_slice(&stack);
                        file.read_to_end(&mut buf).ok()?;
                        return parse_usage_usec(&buf, true);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    /// Alias matching Python's `Cgroups.usage_usec`.
    #[inline]
    pub fn usage_usec(&self, rel: &str) -> Option<u64> {
        self.cpu_usage_us(rel)
    }

    /// List steerable app units under `app.slice` (and optionally known app sub-slices).
    pub fn units(&self, slices: bool) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_units("", slices, &mut out);
        out
    }

    fn collect_units(&self, rel: &str, slices: bool, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(self.unit_path(rel)) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let child = if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            };
            if name.ends_with(".slice") {
                if is_app_slice(name) {
                    if slices {
                        out.push(child.clone());
                    }
                    self.collect_units(&child, slices, out);
                }
            } else if is_app_unit(name) {
                out.push(child);
            }
        }
    }

    /// Collect all PIDs in `rel` and any delegated sub-cgroups beneath it.
    pub fn pids(&self, rel: &str) -> Vec<i32> {
        let mut out = Vec::new();
        self.collect_pids(rel, &mut out);
        out
    }

    fn collect_pids(&self, rel: &str, out: &mut Vec<i32>) {
        if let Ok(text) = fs::read_to_string(self.knob_path(rel, "cgroup.procs")) {
            for tok in text.split_ascii_whitespace() {
                if let Ok(pid) = tok.parse::<i32>() {
                    out.push(pid);
                }
            }
        }
        let Ok(entries) = fs::read_dir(self.unit_path(rel)) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let child = if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            };
            self.collect_pids(&child, out);
        }
    }
}

impl CgroupOps for Cgroups {
    #[inline]
    fn ident(&self, rel: &str) -> Option<u64> {
        Cgroups::ident(self, rel)
    }

    #[inline]
    fn read(&self, rel: &str, knob: &str) -> Option<String> {
        Cgroups::read(self, rel, knob)
    }

    #[inline]
    fn write(&self, rel: &str, knob: &str, value: &str) -> io::Result<()> {
        Cgroups::write(self, rel, knob, value)
    }

    #[inline]
    fn units(&self, slices: bool) -> Vec<String> {
        Cgroups::units(self, slices)
    }
}

fn parse_usage_usec(data: &[u8], eof: bool) -> Option<u64> {
    let mut start = 0;
    while start < data.len() {
        let (line, complete) = match data[start..].iter().position(|&b| b == b'\n') {
            Some(off) => {
                let end = start + off;
                let line = &data[start..end];
                start = end + 1;
                (line, true)
            }
            None => {
                let line = &data[start..];
                start = data.len();
                (line, eof)
            }
        };
        if !complete {
            break;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"usage_usec ") {
            let tok = rest
                .split(|b| b.is_ascii_whitespace())
                .find(|s| !s.is_empty())?;
            return std::str::from_utf8(tok).ok()?.parse::<u64>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "/user.slice/user-1001.slice/user@1001.service";
    const PREFIX: &str = "/user.slice/user-1001.slice/user@1001.service/app.slice";
    const TERM: &str = "app-graphical.slice/app-Hyprland-com.mitchellh.ghostty-1a2b.scope";
    const HELIUM: &str = "app-org.chromium.Chromium-7059.scope";
    const HELIUM_KIDS: &str = "app-launcher-gio-1797980601266569484.service";
    const SPOTIFY: &str = "app-launcher-gio-1797980892399466527.service";
    const DISCORD: &str = "app-flatpak-com.discordapp.Discord-4242.scope";

    #[test]
    fn unit_guard_apps() {
        for name in [
            TERM,
            HELIUM,
            HELIUM_KIDS,
            SPOTIFY,
            DISCORD,
            "app-com.mitchellh.ghostty.service",
            r"app-dbus\x2d:1.2\x2dorg.gnome.Nautilus.slice/dbus-:1.2-org.gnome.Nautilus@0.service",
        ] {
            assert_eq!(app_unit(name), Some(name), "{name}");
        }
    }

    #[test]
    fn unit_guard_never() {
        for name in [
            "podsd.service",
            "speakerguardd-v2-session.service",
            "dconf.service",
            "omarchy-fcitx5.service",
            "xdg-desktop-portal-gtk.service",
            r"app-graphical.slice/app-Hyprland-omarchy\x2dhyprland\x2dmonitor\x2dwatch-f03c67de.scope",
            "app-graphical.slice/app-Hyprland-waybar-1234.scope",
            "app-Hyprland-hyprlock-1.scope",
            "app-hypridle@autostart.service",
            "app-pipewire-1.scope",
            "app-wireplumber-1.scope",
            "app-aurora-settings-1.scope",
            r"app-xdg\x2ddesktop\x2dportal\x2dhyprland-1.scope",
            r"app-dbus\x2d:1.2\x2dx.slice/dbus-:1.2-org.freedesktop.impl.portal.desktop.folio@0.service",
            r"app-dbus\x2d:1.29\x2dx.slice/dbus-:1.29-org.a11y.atspi.Registry@0.service",
            "app-other.slice/app-x.scope",
            "app-models.slice/app-x.scope",
            "app-graphical.slice",
            "",
        ] {
            assert_eq!(app_unit(name), None, "{name}");
        }
    }

    #[test]
    fn unit_guard_other_desktops() {
        for name in [
            "app-sway-firefox-1234.scope",
            "app-niri-foot-1234.scope",
            "app-i3-gimp-12ab.scope",
            r"app-gnome-org.gnome.Nautilus-1234.scope",
            r"app-gnome-gnome\x2dterminal-1.scope",
            "app-org.kde.dolphin@0123abcd.service",
            r"app-app\x2dfoo.slice/app-foo@1.service",
            "app-org.kde.konsole-1234.scope",
            "app-KDE-steam-1.scope",
            r"app-graphical.slice/app-sway-swayimg-1.scope",
            r"app-xfce4\x2dterminal-1.scope",
            "app-shellcheck-1.scope",
        ] {
            assert_eq!(app_unit(name), Some(name), "{name}");
        }

        for name in [
            "kwin_wayland-1.scope",
            "kwin_x11",
            "plasmashell",
            "org.kde.plasmashell",
            "org.kde.kded6",
            "kded5",
            "org.kde.krunner",
            "ksmserver",
            "gnome-shell",
            "mutter",
            "org.gnome.Shell",
            "gnome-session-binary",
            "gsd-power",
            "sway",
            "swaybar",
            "swayidle",
            "swaync",
            "swaylock",
            "niri",
            "xwayland-satellite",
            "i3",
            "i3bar",
            "i3status-rs",
            "waybar",
            "mako",
            "dunst",
            "polybar",
            "picom",
            "bspwm",
            "sxhkd",
            "openbox",
            "xfwm4",
            "xfce4-panel",
            "pipewire-pulse",
            "wireplumber",
            "xdg-desktop-portal-kde",
            "omarchy-menu",
            "aurora-focus",
            "cinnamon",
            "awesome",
        ] {
            for desktop in ["", "sway-", "niri-", "i3-", "KDE-", "gnome-", "Hyprland-"] {
                for tail in ["-1234.scope", "@autostart.service", ".service"] {
                    let combined = format!("{desktop}{name}").replace('-', r"\x2d");
                    let unit = format!("app-{combined}{tail}");
                    assert_eq!(app_unit(&unit), None, "{unit}");
                }
            }
        }
    }

    #[test]
    fn outside_app_slice() {
        let cg = Cgroups::new("/nowhere", PREFIX);
        for path in [
            format!("{SESSION}/session.slice/wayland-wm@hyprland.desktop.service"),
            format!("{SESSION}/session.slice/app-fake.scope"),
            SESSION.to_owned(),
            "/".to_owned(),
            String::new(),
            format!("{SESSION}/app.slice"),
            format!("{SESSION}/app.slice-evil/app-x.scope"),
        ] {
            assert_eq!(cg.unit_of(&path), None, "{path}");
        }
    }

    #[test]
    fn delegated_subcgroup_maps_to_its_unit() {
        let sub = format!("{HELIUM}/surfaces/1.scope");
        assert_eq!(app_unit(&sub), Some(HELIUM));
    }

    #[test]
    fn unescape_edge_cases() {
        assert_eq!(unescape_unit(r"app-foo\x2dbar.scope"), "app-foo-bar.scope");
        assert_eq!(unescape_unit(r"plain.scope"), "plain.scope");
        assert_eq!(unescape_unit(r"bad\xZZ\x2.scope"), r"bad\xZZ\x2.scope");
        assert_eq!(unescape_unit(r"hex\x2D\x2f"), "hex-/");
    }

    #[test]
    fn parse_usage_usec_partial_vs_eof() {
        assert_eq!(parse_usage_usec(b"usage_usec 12345", false), None);
        assert_eq!(parse_usage_usec(b"usage_usec 12345", true), Some(12345));
        assert_eq!(
            parse_usage_usec(b"usage_usec 12345\nuser_usec 10\n", false),
            Some(12345)
        );
    }
}

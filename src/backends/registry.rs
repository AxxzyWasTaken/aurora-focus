//! Backend registry and desktop-aware candidate selection.

/// All supported compositor backend names, in default probe order.
///
/// X11 is last because it also works, less precisely, under window managers
/// that have a backend of their own.
pub const BACKEND_NAMES: &[&str] = &[
    "hyprland", "niri", "sway", "i3", "kwin", "gnome", "x11",
];

fn desktop_to_backend(desktop: &str) -> Option<&'static str> {
    match desktop {
        "hyprland" => Some("hyprland"),
        "niri" => Some("niri"),
        "sway" => Some("sway"),
        "i3" => Some("i3"),
        "kde" => Some("kwin"),
        "gnome" => Some("gnome"),
        _ => None,
    }
}

/// Return backend names to try in priority order.
///
/// When `choice` is not `"auto"`, returns only that choice. Otherwise puts any
/// backends matching `XDG_CURRENT_DESKTOP` (colon-separated, case-insensitive)
/// first so a nested compositor is not picked ahead of the session's own
/// desktop, followed by the remaining entries in [`BACKEND_NAMES`].
pub fn candidates(choice: &str, xdg_current_desktop: Option<&str>) -> Vec<String> {
    if choice != "auto" {
        return vec![choice.to_string()];
    }

    let mut out: Vec<String> = Vec::with_capacity(BACKEND_NAMES.len());

    if let Some(desktops) = xdg_current_desktop {
        for entry in desktops.split(':') {
            let lower = entry.to_ascii_lowercase();
            if let Some(name) = desktop_to_backend(&lower)
                && !out.iter().any(|existing| existing == name)
            {
                out.push(name.to_string());
            }
        }
    }

    for &name in BACKEND_NAMES {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_string());
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_desktop_first_x11_last() {
        let cases = [
            ("Hyprland", "hyprland"),
            ("sway", "sway"),
            ("niri", "niri"),
            ("i3", "i3"),
            ("KDE", "kwin"),
            ("GNOME", "gnome"),
            ("ubuntu:GNOME", "gnome"),
            ("XFCE", "hyprland"),
            ("", "hyprland"),
        ];
        let mut expected_sorted: Vec<String> =
            BACKEND_NAMES.iter().map(|s| (*s).to_string()).collect();
        expected_sorted.sort();

        for (desktop, first) in cases {
            let order = candidates("auto", Some(desktop));
            assert_eq!(order.first().map(String::as_str), Some(first), "{desktop}");
            assert_eq!(order.last().map(String::as_str), Some("x11"), "{desktop}");
            let mut sorted = order.clone();
            sorted.sort();
            assert_eq!(sorted, expected_sorted, "{desktop}");
        }
    }

    #[test]
    fn none_desktop_uses_default_order() {
        let order = candidates("auto", None);
        let expected: Vec<String> = BACKEND_NAMES.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn multiple_desktops_deduplicate_in_order() {
        let order = candidates("auto", Some("KDE:ubuntu:GNOME:kde"));
        assert_eq!(order[0], "kwin");
        assert_eq!(order[1], "gnome");
        assert_eq!(order.len(), BACKEND_NAMES.len());
        assert_eq!(order.last().map(String::as_str), Some("x11"));
    }

    #[test]
    fn explicit_choice_is_the_only_one() {
        assert_eq!(candidates("sway", Some("KDE")), vec!["sway".to_string()]);
        assert_eq!(candidates("x11", None), vec!["x11".to_string()]);
    }
}

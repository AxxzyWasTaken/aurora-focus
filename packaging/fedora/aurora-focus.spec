# Note: Building from source requires the Blood toolchain (https://blood-lang.org) on PATH.
# The legacy Rust implementation is archived on branch `legacy/rust` and tag `v0.2.0`.

Name: aurora-focus
Version: 0.3.0
Release: 1%{?dist}
Summary: Keep apps that are not on screen on the efficiency cores
License: MIT
URL: https://github.com/AxxzyWasTaken/aurora-focus
Source0: %{url}/archive/refs/tags/v%{version}.tar.gz
ExclusiveArch: aarch64 x86_64
BuildRequires: clang systemd-rpm-macros
Requires: pipewire-utils systemd
Recommends: power-profiles-daemon

%description
aurora-focus is a standalone Blood daemon that steers hidden desktop apps onto
efficiency cores via cgroup v2 cpu.uclamp.max and cpu.weight without replacing
the Linux kernel scheduler. Visible apps receive 8:1 CPU priority over hidden
apps, hidden audio streams and sustained background workloads are protected
automatically, and performance mode steps out of the way. Supports Hyprland,
Sway, i3, niri, KDE Plasma 6, GNOME 48-51, and EWMH X11 window managers.

%prep
%autosetup -n %{name}-%{version}

%build
mkdir -p build
BLOOD_DB="%{_builddir}/blood-db" blood build --release -o build/aurora-focus

%check
BLOOD_DB="%{_builddir}/blood-db" blood test

%install
install -Dm755 build/aurora-focus %{buildroot}%{_bindir}/aurora-focus

sed 's|%h/.local/lib/aurora-focus/aurora-focus|%{_bindir}/aurora-focus|g' \
    systemd/aurora-focus.service > aurora-focus.service
install -Dm644 aurora-focus.service %{buildroot}%{_userunitdir}/aurora-focus.service

for prefix in app dbus; do
    for kind in scope service; do
        install -Dm644 "systemd/aurora-focus-${kind}.conf" \
            "%{buildroot}%{_userunitdir}/${prefix}-.${kind}.d/aurora-focus.conf"
    done
done

install -Dm644 -t \
    %{buildroot}%{_datadir}/gnome-shell/extensions/aurora-focus@axxzywastaken.github.io \
    gnome-extension/extension.js gnome-extension/metadata.json

%post
%systemd_user_post aurora-focus.service

%preun
%systemd_user_preun aurora-focus.service

%postun
%systemd_user_postun_with_restart aurora-focus.service

%files
%license LICENSE
%doc README.md
%{_bindir}/aurora-focus
%{_userunitdir}/aurora-focus.service
%dir %{_userunitdir}/app-.scope.d
%{_userunitdir}/app-.scope.d/aurora-focus.conf
%dir %{_userunitdir}/app-.service.d
%{_userunitdir}/app-.service.d/aurora-focus.conf
%dir %{_userunitdir}/dbus-.scope.d
%{_userunitdir}/dbus-.scope.d/aurora-focus.conf
%dir %{_userunitdir}/dbus-.service.d
%{_userunitdir}/dbus-.service.d/aurora-focus.conf
%{_datadir}/gnome-shell/extensions/aurora-focus@axxzywastaken.github.io/

%changelog
* Thu Dec 31 2026 AxxzyWasTaken <axxzytte@gmail.com> - 0.3.0-1
- Promote standalone Blood aurora-focus daemon to main (legacy Rust archived on
  branch legacy/rust and tag v0.2.0) and add thread-level E-core reopt
  confinement and dual P-cluster foreground game isolation.

* Sat Dec 26 2026 AxxzyWasTaken <axxzytte@gmail.com> - 0.2.0-1
- Initial RPM package for the standalone Rust aurora-focus daemon, systemd user
  unit and cgroup drop-ins, and GNOME Shell visibility extension.

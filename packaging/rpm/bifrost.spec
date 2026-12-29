%global debug_package %{nil}
# The installed binary is owned by this package. Bifrost's own in-app updater refuses to
# replace it because of the marker installed next to it, so updates go through rpm.
Name:           bifrost
Version:        0.6.1
Release:        1%{?dist}
Summary:        Share one keyboard, mouse and clipboard across a trusted LAN

License:        MIT
URL:            https://github.com/ynnmuraii/bifrost
Source0:        bifrost-%{version}-linux-x86_64.tar.gz

ExclusiveArch:  x86_64
BuildRequires:  /usr/bin/tar, /usr/bin/gzip
# Runtime libraries are loaded with dlopen (X11, GL, Wayland, PipeWire); only glibc is a hard
# link-time dependency of the release build.
Requires:       glibc >= 2.35
Recommends:     xdg-desktop-portal

%description
Bifrost is a software KVM: it shares keyboard, mouse and an opt-in clipboard between
computers on a trusted local network, with no cloud account and no relay. No screen is
streamed.

This package installs the binary, a desktop entry and icons under /usr. Settings and
pairing live in the user's own ~/.config/bifrost and are never created, changed or removed
by this package.

The installed binary is owned by this package: Bifrost's in-app updater refuses to replace
it and rpm must be used instead.

%prep
%setup -q -c -T
tar -xzf %{SOURCE0}

%install
install -d %{buildroot}%{_bindir}
install -m 0755 bifrost %{buildroot}%{_bindir}/bifrost
# The marker is what tells the in-app updater that this executable belongs to the package.
# It is named after the binary, so a shared directory such as /usr/bin cannot make another
# package's file look package-managed.
printf 'rpm\n' > %{buildroot}%{_bindir}/bifrost.package-managed
chmod 0644 %{buildroot}%{_bindir}/bifrost.package-managed
install -d %{buildroot}%{_datadir}/applications
install -m 0644 packaging/bifrost.desktop %{buildroot}%{_datadir}/applications/bifrost.desktop
install -d %{buildroot}%{_datadir}/icons/hicolor/scalable/apps
install -m 0644 packaging/bifrost.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/bifrost.svg
for size in 16 20 24 32 40 48 64 256; do
    install -d %{buildroot}%{_datadir}/icons/hicolor/${size}x${size}/apps
    install -m 0644 apps/bifrost/assets/icon-${size}.png \
        %{buildroot}%{_datadir}/icons/hicolor/${size}x${size}/apps/bifrost.png
done
install -d %{buildroot}%{_docdir}/bifrost
install -m 0644 packaging/README_RU.txt %{buildroot}%{_docdir}/bifrost/README_RU.txt
install -m 0644 licenses/THIRD_PARTY_NOTICES.md %{buildroot}%{_docdir}/bifrost/THIRD_PARTY_NOTICES.md
install -m 0644 crates/config/examples-data/config.example.toml %{buildroot}%{_docdir}/bifrost/config.example.toml

%post
# Desktop and icon caches only. No firewall rules, no network exposure, no service
# enablement, and nothing that reads or writes a user's home directory.
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database %{_datadir}/applications >/dev/null 2>&1 || :
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t %{_datadir}/icons/hicolor >/dev/null 2>&1 || :
fi
exit 0

%postun
# Removes only what this package installed. ~/.config/bifrost (settings, pairing, identity)
# is the user's data: a package script has no $HOME and must never guess one.
if [ $1 -eq 0 ]; then
    rm -f %{_bindir}/bifrost.package-managed
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database %{_datadir}/applications >/dev/null 2>&1 || :
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t %{_datadir}/icons/hicolor >/dev/null 2>&1 || :
    fi
fi
exit 0

%files
%{_bindir}/bifrost
%{_bindir}/bifrost.package-managed
%{_datadir}/applications/bifrost.desktop
%{_datadir}/icons/hicolor/scalable/apps/bifrost.svg
%{_datadir}/icons/hicolor/*/apps/bifrost.png
%doc %{_docdir}/bifrost/README_RU.txt
%doc %{_docdir}/bifrost/THIRD_PARTY_NOTICES.md
%doc %{_docdir}/bifrost/config.example.toml

%changelog
* Wed Dec 30 2026 Bifrost maintainers <bifrost@localhost> - 0.6.1-1
- Show session support and prevent incompatible self-updates.
* Sun Dec 27 2026 Bifrost maintainers <bifrost@localhost> - 0.6.0-1
- Prepare Bifrost 0.6.0 packages.
* Sat Nov 21 2026 Bifrost maintainers <bifrost@localhost> - 0.5.2-1
- Bifrost 0.5.2: the installed binary is marked package-managed, so the in-app updater
  refuses to replace it and rpm owns the update.

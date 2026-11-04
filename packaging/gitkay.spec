Name:           gitkay
Version:        0.0.7
Release:        1%{?dist}
Summary:        A fast, native Wayland git history viewer
License:        MIT
URL:            https://github.com/selckin/gitkay
Source0:        %{name}-%{version}.tar.gz

# Edition 2024 needs rust >= 1.85, let-chains >= 1.88, and a const
# Duration::from_hours >= 1.91. 1.95 is eframe/egui 0.36's floor, not gitkay's.
BuildRequires:  rust >= 1.95
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  pkg-config
# No GTK/graphene/OpenSSL: nothing in the dependency tree links them (git2 is
# built with default-features = [], so there is no openssl-sys), and
# libgit2-sys compiles the bundled libgit2 with cc, not cmake.

# rpm's auto-requires reads the ELF, and winit/glutin/wayland-sys DLOPEN
# everything windowing-related — nothing reading the ELF can see a dlopen. So the
# sonames the binary names (strings target/release/gitkay) are stated here, or the
# package installs cleanly on a minimal Wayland desktop and then aborts at launch.
# SONAME form rather than package names, which differ per distro
# (libwayland-client on Fedora, libwayland-client0 on openSUSE) while every rpm
# distro's auto-PROVIDES emits the soname. Wayland + EGL + xkbcommon are required;
# the X11 set is the fallback backend, so it is Recommends and a Wayland-only
# system is not made to pull it in. libfontconfig is dlopened by egui's
# system-font fallback (glyphs the configured fonts lack), which degrades to no
# fallback without it, so it is Recommends too. packaging/build-rpm.sh READS these lines
# into the binary repack it builds for the release workflow, so this is the only
# place they are stated; it refuses to build if it reads none.
#
# The `()(64bit)` suffix is part of the provide's NAME on a 64-bit build (a
# 32-bit one provides the bare soname, a different string), so it cannot be
# dropped and there is no macro that renders it correctly on both. Hardcoded,
# because gitkay is 64-bit-only in practice: the release workflow builds x86_64
# and aarch64 and nothing else.
Requires:       libwayland-client.so.0()(64bit)
Requires:       libwayland-egl.so.1()(64bit)
Requires:       libxkbcommon.so.0()(64bit)
Requires:       libEGL.so.1()(64bit)
Recommends:     libX11.so.6()(64bit)
Recommends:     libX11-xcb.so.1()(64bit)
Recommends:     libxcb.so.1()(64bit)
Recommends:     libxkbcommon-x11.so.0()(64bit)
Recommends:     libXcursor.so.1()(64bit)
Recommends:     libXi.so.6()(64bit)
Recommends:     libvulkan.so.1()(64bit)
Recommends:     libfontconfig.so.1()(64bit)

%description
gitkay is a native Wayland git history viewer — gitk, but okay.
Features a commit graph with colored branch lanes, syntax-highlighted
diffs, file list sidebar, search, and Catppuccin Mocha dark theme.
Built with Rust + egui for fast startup and smooth scrolling.

%prep
%autosetup

%build
cargo build --release --locked

%check
cargo test --release --locked

%install
install -Dm755 target/release/gitkay %{buildroot}%{_bindir}/gitkay

%files
%license LICENSE
%doc README.md
%{_bindir}/gitkay

%changelog
* Mon Aug 17 2026 Thomas Matthijs <github@selckin.be> - 0.0.7-1
- cleanup: state each shared rule once, in the code that owns it
- diff, wrap: say when the split is abandoned and when the arena fills
- perf docs: the in-app measurement, on the commit the plan is about
- diff: report the sizes the patch pass read, not the caller's zeroes
- diff: scale the split's worker count with the memory the machine has
- bench: run one shape alone, so peak RSS can be attributed to it
- diff: let the split gate read every delta, not just the first 64
- diff: workers claim their next delta instead of taking a fixed share
- diff: split the patch pass across threads for the build being waited on
- diff pane: slice a tabbed line from its measured row starts
- diff store: a stats hit reads the file table, not every row
- diff pane: the tab census belongs to the build, not to the frame loop
- highlight: one budget type, and a pass that reports what it did
- constants: a bound lives in the module that enforces it
- caches: one place says what share of a budget an entry may take
- history: one taxonomy for which walk ran, not two
- diff: apply the file order instead of sorting back into it
- diffstat: borrow the name column where there is no rename to build
- diff store: the entry-cap log takes the word, not a flag to turn back into one
- diff: one spelling for "drivers, no progress sink"
- ...and 126 more commits

* Mon Aug 03 2026 Thomas Matthijs <github@selckin.be> - 0.0.6-1
- commit-list stats: stop computing a third of the band twice
- history: add --first-parent, showing the mainline only
- graph: clip the lanes to the column the layout reserved
- highlight: quieten the missing-grammar report, and skip binary files
- startup/history: stop making the reader wait for work they did not ask for
- docs: document every config option, and drop claims that were not true
- packaging: fix the install path end to end, and make the version enforceable
- commit list: optional relative dates, using git's own algorithm
- commit list: give the right-hand fields real columns
- commit list: draw +0/-0 in both panes

* Sun Aug 02 2026 Thomas Matthijs <github@selckin.be> - 0.0.5-1
- This fork numbers its own releases from 0.0.1, below the original project's
  1.x line; the versions below are the original project's.
- Packaging corrected: build dependencies now match the dependency tree, and
  the declared Rust version matches edition 2024 + let-chains.

* Tue Mar 25 2026 Marenz <marenz@supradigital.org> - 1.2.0-1
- Any keypress focuses search bar instantly
- Graph auto-scrolls to search matches
- Search match highlight rework (yellow accent bar)
- Branch dimming suppressed during active search

* Sat Mar 22 2026 Marenz <marenz@supradigital.org> - 1.0.0-1
- Initial release
- Commit graph with colored lanes and merge visualization
- Syntax-highlighted diff viewer with file list sidebar
- Search by SHA, author, message, branch, tag
- Native Wayland, Catppuccin Mocha theme

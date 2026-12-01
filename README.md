# torx

The Torx compositor and shell: the desktop itself. Built on smithay, it
draws the top bar, dock, launcher and app menus, decorates windows
(server-side titlebar, or the app's own when it draws one), rounds window
corners and runs the IPC socket that `torxctl` talks to.

It runs two ways: as a window inside another Wayland or X11 session
(winit backend), or natively on a TTY through the DRM/KMS backend for
login sessions (SDDM and friends start it via the `torx-session` script).
Only Dock mode is implemented.

Check out `torx-libs` next to this repo first, it is a path dependency.

## Build

    cargo build --release
    ./target/release/torx --winit      # run nested in your session

## Login session

`data/session/torx-session` starts Torx for a display manager. The
`PKGBUILD` installs it together with the `wayland-sessions` entry.

## Credits

App icons are from the Papirus icon theme (GPL-3.0), see the credits in
`torx-libs`.

GPL-3.0 licensed, see LICENSE.

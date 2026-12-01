# Maintainer: Epiczhul <76625941+Epiczhul@users.noreply.github.com>
# Set this to the GitHub organisation or user that hosts the Torx repositories.
_gh_org=Torx-DE
pkgname=torx-git
pkgver=0.1.0.r0.g0000000
pkgrel=1
pkgdesc='Torx Desktop Environment: Wayland compositor and shell'
arch=(x86_64 aarch64)
url="https://github.com/${_gh_org}/torx"
license=(GPL3)
depends=(libxkbcommon libxkbcommon-x11 wayland mesa libglvnd noto-fonts libinput
         libseat dbus xdg-desktop-portal xdg-desktop-portal-gtk)
makedepends=(git cargo pkgconf)
optdepends=('libx11: run Torx nested in an X11 session'
            'cage: kiosk fallback if the DRM backend cannot start'
            'torxctl: command line control (torxctl mode, torxctl windows, ...)'
            'screw: the Torx terminal emulator'
            'torx-settings: the Torx system settings app')
provides=(torx)
conflicts=(torx)
# The apps build against ../torx-libs, so both repos are checked out side by side.
source=("torx::git+https://github.com/${_gh_org}/torx.git"
        "torx-libs::git+https://github.com/${_gh_org}/torx-libs.git")
sha256sums=(SKIP SKIP)

pkgver() {
    cd "$srcdir/torx"
    git describe --long --tags --abbrev=7 2>/dev/null | sed 's/^v//;s/\([^-]*-g\)/r\1/;s/-/./g' ||
        printf '0.1.0.r%s.g%s' "$(git rev-list --count HEAD)" "$(git rev-parse --short=7 HEAD)"
}

prepare() {
    cd "$srcdir/torx"
    export RUSTUP_TOOLCHAIN=stable
    cargo fetch --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
    cd "$srcdir/torx"
    export RUSTUP_TOOLCHAIN=stable CARGO_TARGET_DIR=target
    cargo build --release --offline
}

package() {
    cd "$srcdir/torx"
    install -Dm755 target/release/torx                -t "$pkgdir/usr/bin/"
    install -Dm755 data/session/torx-session          -t "$pkgdir/usr/bin/"
    install -Dm644 data/sessions/torx.desktop         -t "$pkgdir/usr/share/wayland-sessions/"
    install -Dm644 data/portals/torx-portals.conf     -t "$pkgdir/usr/share/xdg-desktop-portal/"
    install -Dm644 LICENSE                            -t "$pkgdir/usr/share/licenses/$pkgname/"
}

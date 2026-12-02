# Maintainer: ekaksh-12 <ekaksh-12@users.noreply.github.com>
pkgname=blocker
pkgver=0.2.0
pkgrel=1
pkgdesc="A pomodoro timer with website blocking via the system hosts file"
arch=('x86_64')
url="https://github.com/ekaksh-12/blocker"
license=('MIT')
depends=('webkit2gtk-4.1' 'gtk3' 'librsvg' 'libayatana-appindicator')
makedepends=('cargo' 'rust' 'npm' 'patchelf')
source=("$pkgname-$pkgver.tar.gz::https://github.com/ekaksh-12/blocker/archive/refs/tags/v$pkgver.tar.gz")
sha256sums=('SKIP')

build() {
    cd "$pkgname-$pkgver"
    cd desktop/src-tauri
    cargo tauri build --bundles deb
}

package() {
    cd "$pkgname-$pkgver"
    install -Dm755 "target/release/blocker" "$pkgdir/usr/bin/blocker"
    install -Dm755 "desktop/src-tauri/target/release/blocker-desktop" "$pkgdir/usr/bin/blocker-desktop"
    install -Dm644 "desktop/src-tauri/icons/icon.png" "$pkgdir/usr/share/icons/hicolor/256x256/apps/blocker.png"
    install -Dm644 /dev/stdin "$pkgdir/usr/share/applications/blocker.desktop" <<EOF
[Desktop Entry]
Name=Blocker
Exec=blocker-desktop
Icon=blocker
Type=Application
Categories=Utility;
EOF
}
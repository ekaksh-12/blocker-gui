# Maintainer: ekaksh-12 <ekaksh-12@users.noreply.github.com>
pkgname=blocker
pkgver=0.2.5
pkgrel=1
pkgdesc="A pomodoro timer with website blocking via the system hosts file"
arch=('x86_64')
url="https://github.com/ekaksh-12/blocker-gui"
license=('MIT')
depends=('webkit2gtk-4.1' 'gtk3' 'librsvg' 'libayatana-appindicator')
makedepends=('cargo' 'rust' 'git' 'pkgconf')
# A VCS source pinned to the release tag: makepkg checks out exactly v$pkgver,
# so a self-referential archive checksum (which cannot exist for a PKGBUILD
# shipped inside the archive itself) is not used here.
#
# The explicit `blocker::` name matters: without it makepkg derives the checkout
# directory from the repository name (`blocker-gui`), while build() and
# package() cd into "$pkgname" (`blocker`).
source=("blocker::git+https://github.com/ekaksh-12/blocker-gui.git#tag=v$pkgver")
sha256sums=('SKIP')

build() {
    cd "$pkgname"

    # The CLI and the desktop shell are separate manifests; build both so
    # package() never depends on an artifact it did not ask for.
    cargo build --release --locked
    cargo build --release --locked --manifest-path desktop/src-tauri/Cargo.toml
}

package() {
    cd "$pkgname"

    install -Dm755 target/release/blocker "$pkgdir/usr/bin/blocker"
    install -Dm755 desktop/src-tauri/target/release/blocker-desktop \
        "$pkgdir/usr/bin/blocker-desktop"
    install -Dm644 desktop/src-tauri/icons/128x128@2x.png \
        "$pkgdir/usr/share/icons/hicolor/256x256/apps/blocker.png"
    install -Dm644 packaging/blocker.desktop \
        "$pkgdir/usr/share/applications/blocker.desktop"
    # System-level recovery service: a session that outlived its process (reboot
    # or crash) is reconciled by `/usr/bin/blocker resume`, which needs root to
    # write /etc/hosts and /etc/blocker. A user service plus passwordless sudo
    # would be a broader privilege grant for the same effect.
    install -Dm644 packaging/blocker-resume.service \
        "$pkgdir/usr/lib/systemd/system/blocker-resume.service"
    install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}

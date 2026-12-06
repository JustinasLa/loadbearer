#!/bin/sh
# Install the loadbearer CLI (`lb`) from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.sh | sh
#
# Detects the OS and CPU, downloads the matching archive, checks it against the
# release's SHA256SUMS and installs `lb` into ~/.local/bin. On Linux it also
# puts the systemd user unit in ~/.config/systemd/user/ (without enabling it)
# unless one is there already.
#
# Settings (environment variables):
#   LB_VERSION       release tag to install, e.g. v0.1.0 (default: the latest release)
#   LB_INSTALL_DIR   where `lb` goes (default: ~/.local/bin)
#   LB_NO_SERVICE=1  don't install the systemd unit
#   LB_REPO          GitHub repo to download from (default: JustinasLa/loadbearer)
#   LB_BASE_URL      download from this URL instead of GitHub (a dir holding the
#                    archives and SHA256SUMS; used by the release workflow's tests)
set -eu

REPO=${LB_REPO:-JustinasLa/loadbearer}
VERSION=${LB_VERSION:-latest}
INSTALL_DIR=${LB_INSTALL_DIR:-$HOME/.local/bin}

say() { printf 'lb-install: %s\n' "$*"; }
die() { printf 'lb-install: error: %s\n' "$*" >&2; exit 1; }

os=$(uname -s)
arch=$(uname -m)
case "$arch" in
x86_64 | amd64) arch=x86_64 ;;
aarch64 | arm64) arch=aarch64 ;;
*) die "no prebuilt lb for CPU '$arch'; build from source: cargo install --git https://github.com/$REPO" ;;
esac
case "$os" in
Linux) target=$arch-unknown-linux-musl ;;
Darwin) target=$arch-apple-darwin ;;
*) die "no prebuilt lb for '$os'; on Windows, install it inside WSL. Or build from source: cargo install --git https://github.com/$REPO" ;;
esac

if [ -n "${LB_BASE_URL:-}" ]; then
    base=${LB_BASE_URL%/}
elif [ "$VERSION" = latest ]; then
    base=https://github.com/$REPO/releases/latest/download
else
    base=https://github.com/$REPO/releases/download/$VERSION
fi
asset=lb-$target.tar.gz

if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
else
    die "need curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
    die "need sha256sum or shasum to verify the download"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading $asset ($VERSION)"
fetch "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "download failed: $base/SHA256SUMS"

want=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
[ -n "$want" ] || die "$asset is not listed in SHA256SUMS"
got=$(sha256 "$tmp/$asset")
[ "$got" = "$want" ] || die "checksum mismatch for $asset: expected $want, got $got"
say "checksum OK"

tar -xzf "$tmp/$asset" -C "$tmp"
dir=$tmp/lb-$target
[ -f "$dir/lb" ] || die "archive has no lb-$target/lb"

mkdir -p "$INSTALL_DIR"
# Copy then rename, so a running daemon keeps its old binary until it restarts.
cp "$dir/lb" "$INSTALL_DIR/.lb.new"
chmod 755 "$INSTALL_DIR/.lb.new"
mv -f "$INSTALL_DIR/.lb.new" "$INSTALL_DIR/lb"
ver=$("$INSTALL_DIR/lb" --version) || die "$INSTALL_DIR/lb was installed but does not run"
say "installed $ver to $INSTALL_DIR/lb"

unit_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
if [ "$os" = Linux ] && [ -z "${LB_NO_SERVICE:-}" ] && [ -f "$dir/loadbearer.service" ]; then
    if [ -e "$unit_dir/loadbearer.service" ]; then
        say "kept the existing $unit_dir/loadbearer.service"
    else
        mkdir -p "$unit_dir"
        sed "s|%h/.local/bin/lb|$INSTALL_DIR/lb|" "$dir/loadbearer.service" >"$unit_dir/loadbearer.service"
        say "installed the systemd user unit to $unit_dir/loadbearer.service (not enabled)"
    fi
fi

case ":$PATH:" in
*":$INSTALL_DIR:"*) ;;
*) say "note: $INSTALL_DIR is not on your PATH; add it in your shell profile" ;;
esac
cat <<EOF

Next steps:
  mkdir -p ~/.config/loadbearer    # then write config.toml there, listing your machines:
                                   # https://github.com/$REPO/blob/main/examples/config.toml
EOF
if [ "$os" = Linux ]; then
    echo "  systemctl --user daemon-reload && systemctl --user enable --now loadbearer"
fi
echo "  lb doctor"

#!/bin/sh
# Install duet from a GitHub release: detect the platform, download the
# archive, verify its SHA-256 checksum, and put `duet` in ~/.local/bin.
#
#   curl -fsSL https://raw.githubusercontent.com/penso/duet/main/install.sh | sh
#
# Environment:
#   DUET_VERSION      release tag to install, such as v0.1.0 (default: latest)
#   DUET_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#   DUET_REPO         GitHub repository (default: penso/duet)
set -eu

repo="${DUET_REPO:-penso/duet}"
version="${DUET_VERSION:-latest}"
install_dir="${DUET_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf 'duet install: %s\n' "$*" >&2; }
fail() { say "$*"; exit 1; }

need() {
    command -v "$1" >/dev/null 2>&1 || fail "needs \`$1\`, which is not installed"
}

target() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$arch" in
        arm64 | aarch64) arch=aarch64 ;;
        x86_64 | amd64) arch=x86_64 ;;
        *) fail "no build for CPU $arch; use \`cargo install --git https://github.com/$repo duet\`" ;;
    esac
    case "$os" in
        Darwin) echo "$arch-apple-darwin" ;;
        Linux) echo "$arch-unknown-linux-gnu" ;;
        *) fail "no build for $os; use \`cargo install --git https://github.com/$repo duet\`" ;;
    esac
}

download() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --https-only -O "$2" "$1"
    else
        fail "needs curl or wget"
    fi
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail "needs sha256sum or shasum to verify the download"
    fi
}

# The tag `latest` points to: the redirect of /releases/latest.
latest_tag() {
    need curl
    url="$(curl -fsSLI --proto '=https' -o /dev/null -w '%{url_effective}' \
        "https://github.com/$repo/releases/latest")" ||
        fail "no published release of $repo yet"
    tag="${url##*/}"
    case "$tag" in
        v*) echo "$tag" ;;
        *) fail "no published release of $repo yet" ;;
    esac
}

main() {
    need uname
    need tar
    target="$(target)"
    if [ "$version" = latest ]; then
        version="$(latest_tag)"
    fi
    name="duet-$version-$target"
    base="https://github.com/$repo/releases/download/$version"

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT INT TERM
    say "downloading $name"
    download "$base/$name.tar.gz" "$tmp/$name.tar.gz" ||
        fail "could not download $base/$name.tar.gz"
    download "$base/$name.tar.gz.sha256" "$tmp/$name.tar.gz.sha256" ||
        fail "could not download the checksum for $name"

    expected="$(cut -d' ' -f1 <"$tmp/$name.tar.gz.sha256")"
    actual="$(sha256 "$tmp/$name.tar.gz")"
    [ -n "$expected" ] && [ "$expected" = "$actual" ] ||
        fail "checksum mismatch for $name.tar.gz: expected $expected, got $actual"

    tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
    mkdir -p "$install_dir"
    # Replace atomically, so a running duet keeps its binary.
    cp "$tmp/$name/duet" "$install_dir/.duet.new"
    chmod 755 "$install_dir/.duet.new"
    mv -f "$install_dir/.duet.new" "$install_dir/duet"
    say "installed $("$install_dir/duet" --version) to $install_dir/duet"

    case ":$PATH:" in
        *":$install_dir:"*) ;;
        *) say "add $install_dir to your PATH, for example in ~/.profile:
    export PATH=\"$install_dir:\$PATH\"" ;;
    esac
    say "next: \`duet install\` registers duet in your agents; \`duet doctor\` checks it all"
}

main "$@"

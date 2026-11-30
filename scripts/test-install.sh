#!/bin/sh
# Test install.sh offline: a fake release on disk, served by a `curl` stub
# on PATH. Checks the happy path and that a bad checksum installs nothing.
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-gnu ;;
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
    *) echo "skip: no release target for this machine"; exit 0 ;;
esac
version=v9.9.9
name="duet-$version-$target"
release="$work/release"
mkdir -p "$release/$name" "$work/bin"
printf '#!/bin/sh\necho "duet 9.9.9 (test)"\n' >"$release/$name/duet"
chmod 755 "$release/$name/duet"
tar -C "$release" -czf "$release/$name.tar.gz" "$name"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$release/$name.tar.gz" | cut -d' ' -f1 >"$release/sum"
else
    shasum -a 256 "$release/$name.tar.gz" | cut -d' ' -f1 >"$release/sum"
fi
printf '%s  %s.tar.gz\n' "$(cat "$release/sum")" "$name" >"$release/$name.tar.gz.sha256"

# curl stub: `-o FILE URL` copies the URL's file name out of $release.
cat >"$work/bin/curl" <<STUB
#!/bin/sh
out=
while [ \$# -gt 1 ]; do
    case "\$1" in -o) out="\$2"; shift ;; esac
    shift
done
cp "$release/\${1##*/}" "\$out"
STUB
chmod 755 "$work/bin/curl"

run() {
    PATH="$work/bin:$PATH" DUET_VERSION="$version" DUET_INSTALL_DIR="$work/install" \
        sh "$root/install.sh"
}

run
[ "$("$work/install/duet")" = "duet 9.9.9 (test)" ] || { echo "FAIL: not installed"; exit 1; }

rm -rf "$work/install"
echo "0000  $name.tar.gz" >"$release/$name.tar.gz.sha256"
if run 2>"$work/err"; then
    echo "FAIL: a bad checksum was accepted"; exit 1
fi
grep -q "checksum mismatch" "$work/err" || { cat "$work/err"; exit 1; }
[ ! -e "$work/install/duet" ] || { echo "FAIL: installed despite a bad checksum"; exit 1; }
echo "install.sh: ok"

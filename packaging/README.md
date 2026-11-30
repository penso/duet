# Packaging duet

Nothing here is published automatically. The maintainer decides when.

## Releases

`.github/workflows/release.yml` runs when a `v*` tag is pushed. It builds
`duet` for `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`, packs each as
`duet-<tag>-<target>.tar.gz` (binary, README, LICENSE) with a `.sha256`
next to it, and creates a **draft** release with all of them and a
combined `SHA256SUMS`.

To cut one:

1. Set `version` in the root `Cargo.toml`, run `cargo build` so
   `Cargo.lock` follows, and merge that to `main`.
2. Tag and push: `git tag -s v0.1.0 && git push origin v0.1.0`.
3. Review the draft on GitHub, then publish it.

`install.sh` and Homebrew download from published releases only, so they
work once a release is published (and, while the repository is private,
only for people who can read it).

## install.sh

`install.sh` at the repository root picks the archive for the machine,
checks it against its `.sha256`, and installs `duet` to `~/.local/bin`
(`DUET_INSTALL_DIR` changes that, `DUET_VERSION=v0.1.0` pins a release).
`scripts/test-install.sh` tests it offline against a fake release; CI runs
it on macOS and Linux.

## Homebrew

`duet.rb` is a formula template. After publishing a release:

1. Create a tap repository, for example `penso/homebrew-tap`.
2. Copy `duet.rb` to `Formula/duet.rb` there, set `version` (without the
   `v`), and replace each `SHA256_*` with the matching line of the
   release's `SHA256SUMS`.
3. Push it, then check it: `brew install penso/tap/duet && brew test duet &&
   brew audit --strict penso/tap/duet`.
4. Users then run `brew install penso/tap/duet`.

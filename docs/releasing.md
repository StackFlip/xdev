# Releasing `xdev` (Stage 4.1)

`xdev` ships as a single-binary executable (`bin/xdev`) packaged into deterministic
`.tar.gz` archives consumed by `xtoolbox` (`ComponentId::Xdev`).

## Branches and release notes

Start branches from `develop` and send normal pull requests there. When ready
to ship, merge `develop` into `main` with the commit history intact. Wait for
CI on `main`, then tag the tested commit there. Select `main` for manual release
runs. The release workflow rejects tags outside the history of `main`.
Merge any release-only fixes back into `develop`.

Run `cargo run --locked --quiet -p xdev-tasks -- release-notes` to validate all
sections of `CHANGELOG.md`. Append a version to preview the notes offline, or
use `just release-notes <version>`. Use `--ref <commit>` to choose the end of
the range and `--output <file>` to write the result atomically. The
[GitHub releases](https://github.com/StackFlip/xdev/releases) show the
version, change and contributor counts, up to seven highlights and a folded
changelog. Write commit subjects and PR descriptions that explain what users
can do and how to migrate. The comparison starts at the previous release tag,
preferring a previous stable tag for stable releases.

The release job adds GitHub's generated notes. If the Actions secret
`OPENAI_API_KEY` is set, it sends commit subjects and short PR excerpts to
OpenAI for highlights. Without a key or if a service fails, Git history
still supplies the notes. Use `feat:` for highlights, `fix:` and `perf:` for
counts, and `feat!:` or `fix!:` for breaking changes. A matching section in
[CHANGELOG.md](../CHANGELOG.md) is optional. Its introduction and breaking
changes stay visible above the full list.

## Supported Release Targets

| Target Triple | `xtoolbox` Asset Key | Linkage Requirement |
| --- | --- | --- |
| `x86_64-unknown-linux-musl` | `linux-x86_64` | Static musl (no `PT_INTERP`, checked via `file`/`ldd`) |
| `aarch64-unknown-linux-musl` | `linux-aarch64` | Static musl (`-C target-feature=+crt-static`) |
| `x86_64-apple-darwin` | `macos-x86_64` | Native macOS Mach-O |
| `aarch64-apple-darwin` | `macos-aarch64` | Native macOS Mach-O |

## Packaging Locally

Production Linux release tarballs require an installed musl target (`rustup target add x86_64-unknown-linux-musl`) and `musl-tools`:

```bash
./scripts/build-release.sh \
  --target x86_64-unknown-linux-musl \
  --expected-version 0.1.0-dev \
  --out-dir dist
```

For offline local dry runs on a glibc host when no musl toolchain target is installed locally, pass `--allow-glibc-dev`:

```bash
./scripts/build-release.sh \
  --allow-glibc-dev \
  --offline \
  --expected-version 0.1.0-dev \
  --out-dir /tmp/xdev-dist
```

`scripts/build-release.sh` sets `CARGO_INCREMENTAL=0` and `SOURCE_DATE_EPOCH=0`, archives strictly `bin/xdev` (`mode 0755`, `uid/gid 0`, `mtime 0`), verifies the extracted payload hash/size matches the compiled executable, updates `<out-dir>/SHA256SUMS`, and emits `<out-dir>/xdev-<asset-key>.json`.

The script calls the unshipped Rust task `package-release` on the host, even
for cross-compilation. `--offline` applies to both Cargo commands. GitHub
Actions uses the same task binary for `release-version` and `release-assets`.

## CI Matrix & `xtoolbox` Manifest Pinning

1. Pushing a tag `v<version>` matching `[workspace.package].version` in `Cargo.toml` (or triggering `workflow_dispatch`) runs [.github/workflows/release.yml](../.github/workflows/release.yml) across all 4 targets and assembles `xdev-release-assets.json`.
2. On a tag push, the workflow drafts the GitHub release with [generated notes](#branches-and-release-notes), the tarballs and `SHA256SUMS`. Check the draft and publish it on GitHub, or with `gh release edit v<version> --draft=false`.
3. Copy the verified `components.xdev` block (`url`, `sha256`, `bytes`) into `xtoolbox/release/components.template.json`.
4. Verify offline with `tools/xtoolbox-release` (`build-manifest` + `verify-release`) and an isolated `XTOOLBOX_HOME` `xtoolbox install xdev && xtoolbox xdev --version` check before signing and cutting a release.

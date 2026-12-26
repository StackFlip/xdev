# Releasing `xdev` (Stage 4.1)

`xdev` ships as a single-binary executable (`bin/xdev`) packaged into deterministic
`.tar.gz` archives consumed by `xtoolbox` (`ComponentId::Xdev`).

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

## CI Matrix & `xtoolbox` Manifest Pinning

1. Pushing a tag `v<version>` matching `[workspace.package].version` in `Cargo.toml` (or triggering `workflow_dispatch`) runs [.github/workflows/release.yml](../.github/workflows/release.yml) across all 4 targets and assembles `xdev-release-assets.json`.
2. The same workflow drafts the GitHub release with the tarballs and `SHA256SUMS`. Its notes start with the section of the version in [CHANGELOG.md](../CHANGELOG.md) and list all commits since the previous tag below it. Without that section the workflow stops before the builds. Preview them with `just release-notes <version>`. Check the draft and publish it on GitHub, or with `gh release edit v<version> --draft=false`.
3. Copy the verified `components.xdev` block (`url`, `sha256`, `bytes`) into `xtoolbox/release/components.template.json`.
4. Verify offline with `tools/xtoolbox-release` (`build-manifest` + `verify-release`) and an isolated `XTOOLBOX_HOME` `xtoolbox install xdev && xtoolbox xdev --version` check before signing and cutting a release.

# Packaging and releases

Hallmark ships desktop packages for Linux (`.deb`, AppImage, Flatpak manifest),
macOS (`.app` inside `.dmg`) and Windows (MSIX). The toolchain is pinned to Rust
1.100.1 in `rust-toolchain.toml`.

All distributions retain the licence notices required by
[ADR 0001](adr/0001-rune-platform.md): Hallmark's **Apache-2.0** `LICENSE`,
Rune's **MIT** notice (`packaging/licenses/RUNE-MIT.txt`), and the **SIL OFL
1.1** notices for Rune's bundled Inter and IBM Plex Mono fonts
(`packaging/licenses/OFL-1.1-*.txt`), summarised in
`packaging/THIRD_PARTY_NOTICES.md`.

## Local builds

Prerequisites: Python 3.11+, Rust 1.100.1, plus OS packaging tools:

| OS | Tools |
|---|---|
| Linux | `dpkg-deb`, `fuse` (or use `--appimage-extract-and-run`), `appimagetool`, `flatpak`, `flatpak-builder` |
| macOS | Xcode command line tools (`iconutil`, `hdiutil`, `codesign`, `xcrun`) |
| Windows | Windows SDK (`makeappx.exe`, `signtool.exe`), PowerShell |

```sh
# 1. Build the binaries (debug builds include Rune's headless tooling).
cargo build --locked -p hallmark-app -p hallmark-cli

# 2. Linux: .deb + AppImage (AppDir is staged under dist/_linux-build/AppDir).
curl -fsSL -o /tmp/appimagetool.AppImage \
  https://github.com/AppImage/AppImageKit/releases/download/continuous/appimagetool-x86_64.AppImage
chmod +x /tmp/appimagetool.AppImage
python3 scripts/package_linux.py --bin-dir target/debug --out-dir dist \
  --version 0.0.1 --appimagetool /tmp/appimagetool.AppImage

# 3. macOS: Hallmark.app + Hallmark-0.0.1.dmg (unsigned when secrets are unset).
python3 scripts/package_macos.py --bin-dir target/debug --out-dir dist --version 0.0.1

# 4. Windows: Hallmark-0.0.1-x64.msix (unsigned unless --sign / --smoke-self-sign).
python3 scripts/package_windows.py --bin-dir target/debug --out-dir dist --version 0.0.1
```

Verify a package locally:

```sh
python3 scripts/verify_package.py --binary /usr/bin/hallmark-app --version 0.0.1 --headless
./dist/Hallmark-0.0.1-x86_64.AppImage --appimage-extract-and-run --version
python3 scripts/check_packaging.py
```

`scripts/build_icons.py` deterministically renders the PNG/ICO/icon assets from
the same geometry as `packaging/icons/hallmark.svg`; run
`python3 scripts/build_icons.py --check` to confirm committed icons are
reproducible.

## Rune feature flags

Per [ADR 0001](adr/0001-rune-platform.md), Rune's headless CLI flags
(`--snap`, `--tree`, `--script`) are always enabled in debug builds via Rune's
default `devtools` feature, but require `features = ["tooling"]` in release
builds. Shipped release packages are built lean **without** `tooling`; they
always answer `--version` (handled in `crates/hallmark-app/src/main.rs`).

`cargo check --release --locked -p hallmark-app --features hallmark-app/release-tooling`
in `packaging-smoke.yml` verifies that feature compiles. To produce a release-profile
headless smoke binary locally (e.g. for performance checks), pass that feature to
`cargo build --release`.

The release workflow builds **lean release binaries** for shipped packages and
**debug smoke binaries** (unsigned, with Rune's devtools/headless CLI enabled) for
headless PNG and element-tree assertions against the real installer format, so
each release job needs only one optimized build. `packaging-smoke.yml` likewise
uses debug builds, so no extra feature is needed there.

## Signing and notarisation setup

Code signing is gated on repository secrets; when any required secret is absent,
the packaging scripts emit a `::notice::` and produce unsigned packages for
forks and dry runs. Never put secrets in the repository or in logs.

### macOS

| Secret | Contents |
|---|---|
| `MACOS_CERTIFICATE` | Base64-encoded PKCS#12 "Developer ID Application" certificate (`base64 -i cert.p12 \| tr -d '\n'`) |
| `MACOS_CERTIFICATE_PASSWORD` | Password used to export the `.p12` |
| `MACOS_SIGNING_IDENTITY` | Optional SHA-1 hash or name; auto-detected from the certificate if unset |
| `MACOS_NOTARIZATION_USERNAME` | Apple ID for `notarytool` |
| `MACOS_NOTARIZATION_PASSWORD` | App-specific password for `notarytool` |
| `MACOS_NOTARIZATION_TEAM_ID` | Apple Developer Team ID |

With signing secrets set, the workflow creates an ephemeral keychain, runs
`codesign --force --deep --options runtime` on `Hallmark.app` and the `.dmg`,
then (when notarisation secrets are also present) submits both to
`xcrun notarytool submit --wait` and staples the tickets with `xcrun stapler`.
The keychain is deleted at the end of the job.

### Windows

| Secret | Contents |
|---|---|
| `WINDOWS_SIGNING_CERT` | Base64-encoded PKCS#12 code-signing certificate |
| `WINDOWS_SIGNING_PASSWORD` | Password used to export the `.pfx` |
| `WINDOWS_SIGNING_THUMBPRINT` | Optional SHA-1 thumbprint of the cert in `CurrentUser\My` |
| `WINDOWS_PUBLISHER` | Must match the cert subject (default `CN=HuntedRaven7`) |

`AppxManifest.xml` uses `WINDOWS_PUBLISHER` so the package identity matches the
signing certificate. The Windows smoke job generates a throwaway self-signed
dev certificate, adds it to `TrustedPeople`, and uses `Add-AppxPackage` to verify
installation + execution without production secrets.

## Reproducible release workflow

`.github/workflows/release.yml` runs on `v*` tags and `workflow_dispatch`:

1. Deterministic build environment: `SOURCE_DATE_EPOCH` from the commit
   timestamp, `RUSTFLAGS=--remap-path-prefix=$GITHUB_WORKSPACE=/src -C debuginfo=0`,
   `CARGO_INCREMENTAL=0`, `TZ=UTC`, `LC_ALL=C`, `--locked`, pinned Rust 1.100.1
   and pinned `appimagetool` (SHA-256 verified).
2. All package scripts normalise file mtimes to `SOURCE_DATE_EPOCH`.
3. `scripts/generate_changelog.py` derives the release notes from Conventional
   Commits since the previous tag (including `!`/`BREAKING CHANGE:` detection).
4. `scripts/generate_sbom.py` emits a deterministic CycloneDX 1.5 SBOM from
   `Cargo.lock` (all crate versions, checksums, dependency edges and the pinned
   Rune rev).
5. `SHA256SUMS` covers every package, the changelog and the SBOM; the workflow
   runs `sha256sum -c SHA256SUMS` before attaching anything.
6. On `v*` tag pushes, `gh release create` publishes all artifacts with the
   generated changelog. `workflow_dispatch` builds the same bundle as a dry run
   without publishing a Release.

Verify a downloaded release:

```sh
sha256sum -c SHA256SUMS
```

## Flatpak build instructions

`packaging/flatpak/io.github.HuntedRaven7.Hallmark.yml` builds from the local
checkout (`path: ../..`) against `org.freedesktop.Platform//25.08` and installs
rustup with the pinned 1.100.1 toolchain (honouring `rust-toolchain.toml`).
It sets `build-args: [--share=network]` so rustup and cargo can fetch the
toolchain, crates and the pinned Rune dev revision inside the build sandbox.

```sh
# Generate the icon PNGs if they are missing, then validate and build:
python3 scripts/build_icons.py --png-dir packaging/icons
flatpak install -y flathub org.freedesktop.Platform//25.08 org.freedesktop.Sdk//25.08
flatpak-builder --user --install --force-clean build-flatpak \
  packaging/flatpak/io.github.HuntedRaven7.Hallmark.yml
flatpak run io.github.HuntedRaven7.Hallmark --version
```

For Flathub submission, replace the `dir` source with a `git` source pointing at
a `v*` tag and update `releases` in
`packaging/io.github.HuntedRaven7.Hallmark.metainfo.xml`.

### Nightly Flatpak build

`.github/workflows/nightly-flatpak.yml` builds a Flatpak from current `main` every
night at 03:17 UTC (and on `workflow_dispatch`), verifies it with
`flatpak run io.github.HuntedRaven7.Hallmark --version`, and publishes a rolling
`nightly` pre-release containing a single-file `.flatpak` bundle plus `SHA256SUMS`:

```sh
gh release download nightly --pattern 'Hallmark-nightly-*.flatpak'
gh release download nightly --pattern 'SHA256SUMS'
sha256sum -c SHA256SUMS
flatpak install -y ./Hallmark-nightly-*.flatpak
flatpak run io.github.HuntedRaven7.Hallmark
```

Each successful nightly replaces the bundle and checksums on the `nightly` tag so
you can keep testing the latest `main` without waiting for a versioned release.

## E2E install smoke tests

- `.github/workflows/packaging-smoke.yml` runs on PRs that touch packaging files
  only: static metadata/licence checks plus install + `--version`/`--tree`/`--snap`
  on `.deb`, AppImage, `.dmg` and MSIX across Linux, macOS and Windows.
- The release workflow repeats the install smoke tests on every OS using the
  actual shipped package (`--version`) and an unsigned tooling smoke package
  (headless PNG + element tree).

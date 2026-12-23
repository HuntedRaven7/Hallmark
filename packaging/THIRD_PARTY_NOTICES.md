# Third-party notices for Hallmark distributions

Hallmark is licensed under **Apache-2.0** (see `LICENSE`, also shipped as
`usr/share/doc/hallmark/LICENSE` on Linux, `Contents/Resources/LICENSE` in the
macOS `.app`, and `licenses/LICENSE` in the Windows MSIX).

Hallmark's UI is built with [Rune](https://github.com/anomalyco/rune), pinned in
`Cargo.toml` to git rev `c62320682976b6886bfdcc3145913c95ab4bb96e`. Every binary
distribution of Hallmark must retain the following notices verbatim:

## Rune (MIT)

`licenses/RUNE-MIT.txt` — verbatim `LICENSE` from the pinned Rune revision:

    MIT License
    Copyright (c) 2026 Anomaly

Rune's own `THIRD_PARTY_NOTICES.md` at the pinned rev documents additional
third-party assets and libraries used by Rune; it is available at
`https://github.com/anomalyco/rune/blob/c62320682976b6886bfdcc3145913c95ab4bb96e/THIRD_PARTY_NOTICES.md`.

## Bundled fonts (SIL Open Font License 1.1)

Rune's `rune-text-fonts` crate bundles Inter and IBM Plex Mono fonts under the
**SIL Open Font License, Version 1.1**. The OFL requires the licence and copyright
notice to accompany the fonts in any redistribution:

- `licenses/OFL-1.1-Inter.txt` — Copyright (c) 2016 The Inter Project Authors,
  verbatim from `crates/rune-text-fonts/assets/Inter-LICENSE.txt` at the pinned rev.
- `licenses/OFL-1.1-IBMPlexMono.txt` — Copyright © 2017 IBM Corp. with Reserved
  Font Name "Plex", verbatim from
  `crates/rune-text-fonts/assets/IBMPlexMono-LICENSE.txt` at the pinned rev.

These notices are copied into every Linux (`.deb`, AppImage, Flatpak), macOS
(`.app`, `.dmg`) and Windows (MSIX) distribution by the packaging scripts in
`scripts/`. `deny.toml` explicitly permits `OFL-1.1` for these fonts.

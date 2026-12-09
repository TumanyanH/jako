<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Design assets

How themes and assets work is in ARCHITECTURE §16. In short:

- `themes/<name>/theme.toml` is a theme: color and size tokens, and slots that name asset files. Code only ever names tokens and slots, and every slot has a generated fallback.
- `fonts/` holds fonts that themes share. Each font directory carries its license (`fonts/noto/OFL.txt`).
- `incoming/<date>-<name>/` is where a new batch lands. Run `cargo xtask assets intake assets/incoming/<batch>` to get `INTAKE.md`: what each file is, the slot it would fill, whether it converts, whether the batch has a license, and which slots are still missing. Nothing is changed until the proposal is copied into a theme.
- `mockups/` holds design references. They are not shipped.

The build (`cargo xtask iso`) installs every theme at `/os/share/themes/<name>`: fonts are baked into atlases at the theme's sizes and PNGs into raw images, so the OS needs neither a font parser nor an image decoder.

// SPDX-License-Identifier: GPL-2.0-only
//! Themes and design assets (ARCHITECTURE §16, ROADMAP U1).
//!
//! - [`themes`] turns every `assets/themes/<name>/` into the files of an
//!   installed theme (`share/themes/<name>/...` in the OS image): fonts are
//!   baked into atlases at the theme's sizes, PNGs become raw images, and
//!   the theme file is rewritten so its slots name the converted files.
//! - [`intake`] (`cargo xtask assets intake DIR`) inventories a batch of
//!   design assets, proposes slots for it, checks it converts and carries a
//!   license, and writes `DIR/INTAKE.md`. It changes no theme: the
//!   proposal is reviewed and applied by hand.

use crate::{Result, root};
use jako_theme::font::{Atlas, Glyph, baked_chars};
use jako_theme::image::Image;
use jako_theme::raster::{Point, Raster, pt};
use jako_theme::{ICON_GROUPS, SLOTS, Size, SlotKind, THEMES_DIR, Theme, slot_kind, theme_name_ok};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// The installed files of every theme in `assets/themes`, as
/// `(path in the OS image, bytes)`.
pub fn themes() -> Result<Vec<(String, Vec<u8>)>> {
    let dir = root().join("assets/themes");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if !theme_name_ok(&name) {
            return Err(format!("assets/themes/{name}: not a valid theme name"));
        }
        out.extend(install(&dir.join(&name), &name)?);
    }
    Ok(out)
}

/// The installed files of one theme.
fn install(dir: &Path, name: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let file = dir.join(jako_theme::THEME_FILE);
    let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let (mut theme, warnings) = Theme::parse_source(&text);
    if let Some(w) = warnings.first() {
        return Err(format!("{}:{}: {}", file.display(), w.line, w.what));
    }
    let base = format!("{THEMES_DIR}/{name}");
    let mut out = Vec::new();
    let slots = std::mem::take(&mut theme.slots);
    for (slot, src) in slots {
        let path = dir.join(&src);
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let installed = format!("slots/{}", slot.replace('/', "-"));
        let (installed, data) = match slot_kind(&slot) {
            Some(SlotKind::Font) => {
                let px = match slot.as_str() {
                    "font/mono" => theme.size(Size::FontMono),
                    _ => theme.size(Size::FontUi),
                };
                let atlas = bake_font(&bytes, px.max(4) as u16)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                (format!("{installed}.jfa"), atlas.encode())
            }
            Some(SlotKind::Image) => {
                let img = decode_png(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                (format!("{installed}.jim"), img.encode())
            }
            None => return Err(format!("{}: unknown slot `{slot}`", file.display())),
        };
        out.push((format!("{base}/{installed}"), data));
        theme.slots.insert(slot, installed);
    }
    out.push((
        format!("{base}/{}", jako_theme::THEME_FILE),
        theme.to_toml().into_bytes(),
    ));
    Ok(out)
}

/// Feeds a glyph outline to the rasterizer, scaled and shifted into the
/// glyph's pixel box (y down).
struct Outline<'a> {
    r: &'a mut Raster,
    scale: f32,
    x0: f32,
    y0: f32,
    start: Point,
    last: Point,
}

impl Outline<'_> {
    fn map(&self, x: f32, y: f32) -> Point {
        pt(x * self.scale - self.x0, -y * self.scale - self.y0)
    }
}

impl ttf_parser::OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let p = self.map(x, y);
        self.start = p;
        self.last = p;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.map(x, y);
        self.r.line(self.last, p);
        self.last = p;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (c, p) = (self.map(x1, y1), self.map(x, y));
        self.r.quad(self.last, c, p);
        self.last = p;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (c0, c1, p) = (self.map(x1, y1), self.map(x2, y2), self.map(x, y));
        self.r.cubic(self.last, c0, c1, p);
        self.last = p;
    }
    fn close(&mut self) {
        if self.last != self.start {
            self.r.line(self.last, self.start);
        }
        self.last = self.start;
    }
}

/// Rasterize a TrueType/OpenType font at `px` pixels per em.
pub fn bake_font(ttf: &[u8], px: u16) -> Result<Atlas> {
    let face = ttf_parser::Face::parse(ttf, 0).map_err(|e| format!("not a font: {e}"))?;
    let scale = f32::from(px) / f32::from(face.units_per_em());
    let ascent = (f32::from(face.ascender()) * scale).ceil();
    let descent = (f32::from(face.descender()) * scale).floor();
    let gap = (f32::from(face.line_gap()) * scale).round();
    let mut glyphs = Vec::new();
    for ch in baked_chars() {
        let Some(id) = face.glyph_index(ch) else {
            continue;
        };
        let advance = f32::from(face.glyph_hor_advance(id).unwrap_or(0)) * scale;
        let advance = (advance * 64.0).round() as i32;
        let mut glyph = Glyph {
            ch,
            advance,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            coverage: Vec::new(),
        };
        if let Some(b) = face.glyph_bounding_box(id) {
            let x0 = (f32::from(b.x_min) * scale).floor();
            let x1 = (f32::from(b.x_max) * scale).ceil();
            let y0 = (-f32::from(b.y_max) * scale).floor();
            let y1 = (-f32::from(b.y_min) * scale).ceil();
            let (w, h) = ((x1 - x0) as usize + 1, (y1 - y0) as usize + 1);
            let mut r = Raster::new(w, h);
            let mut o = Outline {
                r: &mut r,
                scale,
                x0,
                y0,
                start: pt(0.0, 0.0),
                last: pt(0.0, 0.0),
            };
            face.outline_glyph(id, &mut o);
            glyph.x = x0 as i16;
            glyph.y = y0 as i16;
            glyph.w = w as u16;
            glyph.h = h as u16;
            glyph.coverage = r.coverage();
        }
        glyphs.push(glyph);
    }
    if !glyphs.iter().any(|g| g.ch == 'M') {
        return Err(String::from("the font has no Latin letters"));
    }
    Ok(Atlas {
        size: px,
        line_height: (ascent - descent + gap).max(1.0) as u16,
        ascent: ascent as i16,
        glyphs,
    })
}

/// Decode a PNG into an image with alpha.
pub fn decode_png(bytes: &[u8]) -> Result<Image> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = d.read_info().map_err(|e| format!("not a PNG: {e}"))?;
    let size = reader
        .output_buffer_size()
        .ok_or("PNG too large to decode")?;
    let mut buf = vec![0u8; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG: {e}"))?;
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || w > jako_theme::image::MAX_SIDE || h > jako_theme::image::MAX_SIDE {
        return Err(format!("PNG is {w}x{h}"));
    }
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return Err(String::from("indexed PNG was not expanded")),
    };
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        let row = &buf[y * info.line_size..][..w as usize * channels];
        for p in row.chunks_exact(channels) {
            let (r, g, b, a) = match *p {
                [v] => (v, v, v, 255),
                [v, a] => (v, v, v, a),
                [r, g, b] => (r, g, b, 255),
                [r, g, b, a] => (r, g, b, a),
                _ => unreachable!(),
            };
            px.push(u32::from_be_bytes([a, r, g, b]));
        }
    }
    Ok(Image { w, h, px })
}

// ---- intake ------------------------------------------------------------

/// What a file in a batch is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Font,
    Png,
    Svg,
    Palette,
    Mockup,
    License,
    Other,
}

/// One file of a batch and what the intake proposes for it.
#[derive(Debug, Clone)]
struct Item {
    rel: String,
    kind: Kind,
    slot: Option<String>,
    check: String,
}

/// Application ids that have (or will have) an `icon/app/<id>` slot.
const KNOWN_APPS: &[&str] = &["jsh", "jnote", "files", "settings", "terminal", "updates"];

fn files_under(dir: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result {
    let mut entries: Vec<_> = fs::read_dir(dir.join(rel))
        .map_err(|e| format!("{}: {e}", dir.join(rel).display()))?
        .filter_map(std::result::Result::ok)
        .collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for e in entries {
        let r = rel.join(e.file_name());
        if e.path().is_dir() {
            files_under(dir, &r, out)?;
        } else {
            out.push(r);
        }
    }
    Ok(())
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn classify(rel: &Path) -> Kind {
    let name = rel
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ext = rel
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let in_dir = |d: &str| {
        rel.components()
            .any(|c| c.as_os_str().to_string_lossy().to_lowercase().contains(d))
    };
    if name.starts_with("license")
        || name.starts_with("licence")
        || name.starts_with("copying")
        || name.starts_with("ofl")
    {
        return Kind::License;
    }
    if in_dir("mockup") {
        return Kind::Mockup;
    }
    match ext.as_str() {
        "ttf" | "otf" => Kind::Font,
        "png" => Kind::Png,
        "svg" => Kind::Svg,
        "toml" => Kind::Palette,
        _ => Kind::Other,
    }
}

/// The slot a file most likely fills, from its path.
fn propose(rel: &Path, kind: &Kind) -> Option<String> {
    let lower = rel.to_string_lossy().to_lowercase();
    let stem = slug(&rel.file_stem()?.to_string_lossy());
    match kind {
        Kind::Font => Some(String::from(
            if ["mono", "code", "term"].iter().any(|k| lower.contains(k)) {
                "font/mono"
            } else {
                "font/ui"
            },
        )),
        Kind::Png | Kind::Svg => {
            if ["wallpaper", "background", "backdrop"]
                .iter()
                .any(|k| lower.contains(k))
            {
                return Some(String::from("wallpaper/default"));
            }
            if ["cursor", "pointer"].iter().any(|k| lower.contains(k)) {
                return Some(String::from("cursor/default"));
            }
            let parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                .collect();
            let group = ICON_GROUPS
                .iter()
                .find(|g| parts.iter().any(|p| p == *g || *p == format!("{g}s")));
            let group = match group {
                Some(g) => *g,
                None if lower.contains("icon") => {
                    if KNOWN_APPS.contains(&stem.as_str()) {
                        "app"
                    } else {
                        "action"
                    }
                }
                None => return None,
            };
            let slot = format!("icon/{group}/{stem}");
            slot_kind(&slot).map(|_| slot)
        }
        _ => None,
    }
}

fn check(dir: &Path, rel: &Path, kind: &Kind) -> String {
    let bytes = match fs::read(dir.join(rel)) {
        Ok(b) => b,
        Err(e) => return format!("unreadable: {e}"),
    };
    match kind {
        Kind::Font => match ttf_parser::Face::parse(&bytes, 0) {
            Ok(face) => {
                let family = face
                    .names()
                    .into_iter()
                    .find(|n| n.name_id == ttf_parser::name_id::FULL_NAME && n.is_unicode())
                    .and_then(|n| n.to_string())
                    .unwrap_or_else(|| String::from("unnamed"));
                match bake_font(&bytes, 15) {
                    Ok(a) => format!("ok: {family}, {} glyphs baked at 15 px", a.glyphs.len()),
                    Err(e) => format!("**does not bake:** {e}"),
                }
            }
            Err(e) => format!("**not a font:** {e}"),
        },
        Kind::Png => match decode_png(&bytes) {
            Ok(img) => format!("ok: {}x{}", img.w, img.h),
            Err(e) => format!("**does not decode:** {e}"),
        },
        Kind::Svg => String::from(
            "**needs a PNG export:** the intake has no SVG rasterizer yet; export at the slot's size",
        ),
        Kind::Palette => {
            let text = String::from_utf8_lossy(&bytes);
            let (_, w) = Theme::parse_source(&text);
            if w.is_empty() {
                String::from("ok: theme tokens, applicable as a theme.toml")
            } else {
                format!(
                    "{} warning(s), first: line {}: {}",
                    w.len(),
                    w[0].line,
                    w[0].what
                )
            }
        }
        Kind::Mockup => String::from("reference only, not shipped (copy to assets/mockups/)"),
        Kind::License => String::from("license"),
        Kind::Other => String::from("not used: unknown file type"),
    }
}

/// `cargo xtask assets intake DIR`: write `DIR/INTAKE.md`. Fails (after
/// writing the report) if the batch has no license file.
pub fn intake(dir: &Path) -> Result {
    let report = intake_report(dir)?;
    let out = dir.join("INTAKE.md");
    fs::write(&out, &report.text).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("intake: wrote {}", out.display());
    if !report.licensed {
        return Err(String::from(
            "the batch has no LICENSE/COPYING/OFL file; it cannot be shipped until it has one",
        ));
    }
    Ok(())
}

struct Report {
    text: String,
    licensed: bool,
}

fn intake_report(dir: &Path) -> Result<Report> {
    let mut files = Vec::new();
    files_under(dir, Path::new(""), &mut files)?;
    files.retain(|f| f != Path::new("INTAKE.md"));
    let items: Vec<Item> = files
        .iter()
        .map(|rel| {
            let kind = classify(rel);
            Item {
                rel: rel.to_string_lossy().replace('\\', "/"),
                slot: propose(rel, &kind),
                check: check(dir, rel, &kind),
                kind,
            }
        })
        .collect();
    let licensed = items.iter().any(|i| i.kind == Kind::License);
    let mut by_slot: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for i in &items {
        if let Some(s) = &i.slot {
            by_slot.entry(s).or_default().push(i);
        }
    }

    let mut t = String::new();
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = writeln!(t, "<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->");
    let _ = writeln!(t, "# Intake report: {name}\n");
    let _ = writeln!(
        t,
        "Generated by `cargo xtask assets intake`. Nothing was changed: review the proposed slots, then copy what you accept into a theme under `assets/themes/` (ARCHITECTURE §16).\n"
    );
    let _ = writeln!(
        t,
        "**License:** {}\n",
        if licensed {
            "found."
        } else {
            "**missing.** Add a LICENSE, COPYING or OFL file that allows redistribution before any of this ships."
        }
    );
    let _ = writeln!(
        t,
        "## Files\n\n| File | Kind | Proposed slot | Check |\n|---|---|---|---|"
    );
    for i in &items {
        let _ = writeln!(
            t,
            "| `{}` | {:?} | {} | {} |",
            i.rel,
            i.kind,
            i.slot
                .as_deref()
                .map_or(String::from("—"), |s| format!("`{s}`")),
            i.check
        );
    }
    let conflicts: Vec<_> = by_slot.iter().filter(|(_, v)| v.len() > 1).collect();
    if !conflicts.is_empty() {
        let _ = writeln!(t, "\n## Slots with more than one candidate\n");
        for (slot, v) in conflicts {
            let names: Vec<_> = v.iter().map(|i| format!("`{}`", i.rel)).collect();
            let _ = writeln!(t, "- `{slot}`: {}", names.join(", "));
        }
    }
    let _ = writeln!(t, "\n## Proposed `[slots]`\n\n```toml\n[slots]");
    for (slot, v) in &by_slot {
        if let Some(i) = v.first().filter(|i| i.kind != Kind::Svg) {
            let _ = writeln!(t, "\"{slot}\" = \"<path to>/{}\"", i.rel);
        }
    }
    let _ = writeln!(t, "```\n\n## Slots still missing\n");
    let mut missing: Vec<String> = SLOTS
        .iter()
        .map(|(s, _)| String::from(*s))
        .chain(KNOWN_APPS.iter().map(|a| format!("icon/app/{a}")))
        .filter(|s| !by_slot.contains_key(s.as_str()))
        .collect();
    missing.sort();
    if missing.is_empty() {
        let _ = writeln!(
            t,
            "None: every fixed slot and known app icon has a candidate."
        );
    } else {
        let _ = writeln!(
            t,
            "These render with their generated fallbacks until an asset arrives:\n"
        );
        for m in missing {
            let _ = writeln!(t, "- `{m}`");
        }
    }
    Ok(Report { text: t, licensed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jako-intake-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut e = png::Encoder::new(&mut out, w, h);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            let mut wr = e.write_header().unwrap();
            let data: Vec<u8> = (0..w * h).flat_map(|i| [i as u8, 2, 3, 255]).collect();
            wr.write_image_data(&data).unwrap();
        }
        out
    }

    #[test]
    fn pngs_decode_with_alpha() {
        let img = decode_png(&png(3, 2)).unwrap();
        assert_eq!((img.w, img.h), (3, 2));
        assert_eq!(img.px[1], 0xFF01_0203);
        assert!(decode_png(b"not a png").is_err());
    }

    #[test]
    fn the_shipped_fonts_bake() {
        let ui = fs::read(root().join("assets/fonts/noto/NotoSans-Regular.ttf")).unwrap();
        let a = bake_font(&ui, 15).unwrap();
        assert!(a.glyphs.len() > 200, "{} glyphs", a.glyphs.len());
        let m = a.glyph('M').unwrap();
        assert!(m.w >= 10 && m.h >= 10, "M is {}x{}", m.w, m.h);
        assert!(
            m.coverage.iter().filter(|&&c| c > 200).count() > 20,
            "M has ink"
        );
        let back = Atlas::parse(&a.encode()).unwrap();
        assert_eq!(back, a);
        let mono = fs::read(root().join("assets/fonts/noto/NotoSansMono-Regular.ttf")).unwrap();
        let m = bake_font(&mono, 15).unwrap();
        assert_eq!(
            m.glyph('i').unwrap().advance,
            m.glyph('W').unwrap().advance,
            "monospaced"
        );
    }

    #[test]
    fn every_shipped_theme_installs() {
        let files = themes().unwrap();
        for name in ["jako-dark", "jako-light", "fallback"] {
            let toml = files
                .iter()
                .find(|(p, _)| *p == format!("{THEMES_DIR}/{name}/theme.toml"))
                .unwrap_or_else(|| panic!("no {name}"));
            let (t, w) = Theme::parse(std::str::from_utf8(&toml.1).unwrap());
            assert!(w.is_empty(), "{name}: {w:?}");
            for path in t.slots.values() {
                let full = format!("{THEMES_DIR}/{name}/{path}");
                assert!(files.iter().any(|(p, _)| *p == full), "{name}: no {full}");
            }
        }
    }

    #[test]
    fn intake_proposes_slots_and_reports_gaps() {
        let d = tmp("batch");
        fs::create_dir_all(d.join("icons/apps")).unwrap();
        fs::create_dir_all(d.join("mockups")).unwrap();
        fs::write(d.join("Wallpaper Dusk.png"), png(8, 4)).unwrap();
        fs::write(d.join("icons/apps/jsh.png"), png(4, 4)).unwrap();
        fs::write(d.join("icons/apps/jnote.svg"), "<svg/>").unwrap();
        fs::write(d.join("mockups/home.png"), png(2, 2)).unwrap();
        fs::copy(
            root().join("assets/fonts/noto/NotoSansMono-Regular.ttf"),
            d.join("CodeFont.ttf"),
        )
        .unwrap();
        fs::write(d.join("palette.toml"), "[color]\naccent = \"#ff0000\"\n").unwrap();

        let err = intake(&d).unwrap_err();
        assert!(err.contains("LICENSE"), "{err}");
        let r = fs::read_to_string(d.join("INTAKE.md")).unwrap();
        assert!(r.contains("**missing.**"));
        assert!(
            r.contains("| `Wallpaper Dusk.png` | Png | `wallpaper/default` | ok: 8x4 |"),
            "{r}"
        );
        assert!(r.contains("`icon/app/jsh`"));
        assert!(r.contains("`icon/app/jnote` | **needs a PNG export"), "{r}");
        assert!(r.contains("`font/mono`"));
        assert!(r.contains("| `mockups/home.png` | Mockup | — |"));
        assert!(r.contains("ok: theme tokens"));
        assert!(r.contains("- `font/ui`"), "font/ui is still missing");
        assert!(r.contains("- `cursor/default`"));
        assert!(!r.contains("- `icon/app/jsh`"));

        fs::write(d.join("LICENSE"), "CC0").unwrap();
        intake(&d).unwrap();
        let r = fs::read_to_string(d.join("INTAKE.md")).unwrap();
        assert!(r.contains("**License:** found."));
        let _ = fs::remove_dir_all(&d);
    }
}

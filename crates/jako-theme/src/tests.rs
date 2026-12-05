// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use crate::draw::{Canvas, Font, Rect, blend, lerp};
use crate::font::{Atlas, AtlasError, Glyph};
use crate::image::Image;
use crate::raster::{Raster, pt};
use alloc::string::ToString;
use alloc::vec;

const SAMPLE: &str = r##"
# SPDX-License-Identifier: MIT OR Apache-2.0
name = "Sample \"dark\""

[color]
desktop = "#112233"   # comment
accent = "#ABCDEF"

[size]
bar = 30
pad = 1_0

[slots]
"font/ui" = "slots/font-ui.jfa"
"icon/app/jsh" = "icons/jsh.jim"
"##;

#[test]
fn parses_tokens_and_slots() {
    let (t, w) = Theme::parse(SAMPLE);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(t.name, "Sample \"dark\"");
    assert_eq!(t.color(Color::Desktop), 0x112233);
    assert_eq!(t.color(Color::Accent), 0xABCDEF);
    assert_eq!(t.color(Color::Bar), Color::Bar.default_value());
    assert_eq!(t.size(Size::Bar), 30);
    assert_eq!(t.size(Size::Pad), 10);
    assert_eq!(t.size(Size::Title), Size::Title.default_value());
    assert_eq!(t.slot("font/ui"), Some("slots/font-ui.jfa"));
    assert_eq!(t.slot("icon/app/jsh"), Some("icons/jsh.jim"));
    assert_eq!(t.slot("font/mono"), None);
}

#[test]
fn an_empty_theme_is_all_defaults() {
    let (t, w) = Theme::parse("");
    assert!(w.is_empty());
    assert_eq!(t, Theme::default());
    for c in Color::ALL {
        assert_eq!(t.color(*c), c.default_value());
    }
}

#[test]
fn problems_are_warnings_and_keep_defaults() {
    let text = "[color]\ndesktop = \"#12345\"\nnope = \"#000000\"\n[size]\nbar = -3\n\
                bar = 99999\n[slots]\n\"font/ui\" = \"/abs.jfa\"\n\"font/ui\" = \"../x.jfa\"\n\
                \"icon/bogus/x\" = \"a.jim\"\n[weird\nkey =\n[other]\nx = 1\n";
    let (t, w) = Theme::parse(text);
    assert_eq!(t.color(Color::Desktop), Color::Desktop.default_value());
    assert_eq!(t.size(Size::Bar), Size::Bar.default_value());
    assert!(t.slots.is_empty());
    let lines: alloc::vec::Vec<usize> = w.iter().map(|w| w.line).collect();
    assert_eq!(lines, [2, 3, 5, 6, 8, 9, 10, 11, 12, 14], "{w:?}");
}

#[test]
fn source_themes_may_name_shared_files() {
    let text = "[slots]\n\"font/ui\" = \"../../fonts/noto/NotoSans-Regular.ttf\"\n";
    assert!(Theme::parse(text).0.slots.is_empty());
    let (t, w) = Theme::parse_source(text);
    assert!(w.is_empty());
    assert_eq!(
        t.slot("font/ui"),
        Some("../../fonts/noto/NotoSans-Regular.ttf")
    );
}

#[test]
fn canonical_toml_round_trips() {
    let (t, _) = Theme::parse(SAMPLE);
    let text = t.to_toml();
    let (back, w) = Theme::parse(&text);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(back, t);
}

#[test]
fn slot_names() {
    assert_eq!(slot_kind("font/ui"), Some(SlotKind::Font));
    assert_eq!(slot_kind("wallpaper/default"), Some(SlotKind::Image));
    assert_eq!(slot_kind("icon/mime/text-plain"), Some(SlotKind::Image));
    assert_eq!(slot_kind("icon/app/"), None);
    assert_eq!(slot_kind("icon/app/a b"), None);
    assert_eq!(slot_kind("sound/beep"), None);
    assert!(theme_name_ok("jako-dark"));
    assert!(!theme_name_ok("../x"));
    assert!(!theme_name_ok(""));
}

#[test]
fn blending_and_gradients() {
    assert_eq!(blend(0x000000, 0xFFFFFF, 255), 0xFFFFFF);
    assert_eq!(blend(0x000000, 0xFFFFFF, 0), 0x000000);
    assert_eq!(blend(0x000000, 0xFF0000, 128), 0x800000);
    assert_eq!(lerp(0x000000, 0x0000FF, 0, 10), 0x000000);
    assert_eq!(lerp(0x000000, 0x0000FF, 10, 10), 0x0000FF);
    let mut px = vec![0u32; 4 * 5];
    let mut cv = Canvas::new(&mut px, 4, 5);
    cv.gradient(Rect::new(0, 0, 4, 5), 0x000000, 0x0000FF);
    assert_eq!(px[0], 0);
    assert_eq!(px[4 * 4 + 3], 0xFF);
}

/// Total coverage of a filled shape equals its area.
fn area(r: &Raster) -> f32 {
    r.coverage().iter().map(|&c| f32::from(c) / 255.0).sum()
}

#[test]
fn a_square_covers_its_area() {
    // A 4x4 square at a fractional offset, clockwise.
    let mut r = Raster::new(8, 8);
    let (a, b, c, d) = (pt(1.5, 1.25), pt(5.5, 1.25), pt(5.5, 5.25), pt(1.5, 5.25));
    r.line(a, b);
    r.line(b, c);
    r.line(c, d);
    r.line(d, a);
    assert!((area(&r) - 16.0).abs() < 0.1, "area {}", area(&r));
    let cov = r.coverage();
    assert_eq!(cov[3 * 8 + 3], 255, "inside is full");
    assert_eq!(cov[7 * 8 + 7], 0, "outside is empty");
    assert!((120..=135).contains(&cov[3 * 8 + 1]), "half-covered edge");
}

#[test]
fn winding_direction_does_not_matter_and_holes_cancel() {
    let mut cw = Raster::new(10, 10);
    let mut ccw = Raster::new(10, 10);
    let sq = [pt(1.0, 1.0), pt(9.0, 1.0), pt(9.0, 9.0), pt(1.0, 9.0)];
    for i in 0..4 {
        cw.line(sq[i], sq[(i + 1) % 4]);
        ccw.line(sq[(i + 1) % 4], sq[i]);
    }
    assert_eq!(cw.coverage(), ccw.coverage());
    // A counter-wound inner square makes a hole: 64 - 16.
    let hole = [pt(3.0, 3.0), pt(3.0, 7.0), pt(7.0, 7.0), pt(7.0, 3.0)];
    for i in 0..4 {
        cw.line(hole[i], hole[(i + 1) % 4]);
    }
    assert!((area(&cw) - 48.0).abs() < 0.1, "area {}", area(&cw));
}

#[test]
fn curves_approximate_a_circle() {
    // Four cubic arcs of radius 10 around (12, 12).
    let k = 0.552_284_8 * 10.0;
    let (cx, cy) = (12.0, 12.0);
    let mut r = Raster::new(24, 24);
    let p = |x: f32, y: f32| pt(cx + x, cy + y);
    r.cubic(p(10.0, 0.0), p(10.0, k), p(k, 10.0), p(0.0, 10.0));
    r.cubic(p(0.0, 10.0), p(-k, 10.0), p(-10.0, k), p(-10.0, 0.0));
    r.cubic(p(-10.0, 0.0), p(-10.0, -k), p(-k, -10.0), p(0.0, -10.0));
    r.cubic(p(0.0, -10.0), p(k, -10.0), p(10.0, -k), p(10.0, 0.0));
    let want = core::f32::consts::PI * 100.0;
    assert!(
        (area(&r) - want).abs() < 1.0,
        "area {} want {want}",
        area(&r)
    );
    // A quadratic triangle-ish shape stays within its bounds.
    let mut q = Raster::new(8, 8);
    q.quad(pt(0.0, 8.0), pt(4.0, -8.0), pt(8.0, 8.0));
    q.line(pt(8.0, 8.0), pt(0.0, 8.0));
    assert!(area(&q) > 10.0 && area(&q) < 64.0);
}

#[test]
fn edges_outside_the_raster_are_clipped_safely() {
    let mut r = Raster::new(4, 4);
    r.line(pt(-5.0, -5.0), pt(50.0, 50.0));
    r.line(pt(50.0, 50.0), pt(-5.0, 50.0));
    r.line(pt(-5.0, 50.0), pt(-5.0, -5.0));
    let cov = r.coverage();
    assert_eq!(cov.len(), 16);
}

fn sample_atlas() -> Atlas {
    Atlas {
        size: 10,
        line_height: 12,
        ascent: 9,
        glyphs: vec![
            Glyph {
                ch: 'b',
                advance: 6 * 64,
                x: 0,
                y: -7,
                w: 2,
                h: 2,
                coverage: vec![255, 0, 0, 255],
            },
            Glyph {
                ch: '?',
                advance: 5 * 64,
                x: 1,
                y: -6,
                w: 1,
                h: 1,
                coverage: vec![200],
            },
        ],
    }
}

#[test]
fn atlases_round_trip_and_reject_bad_input() {
    let a = sample_atlas();
    let bytes = a.encode();
    let back = Atlas::parse(&bytes).unwrap();
    assert_eq!(back.glyphs[0].ch, '?', "sorted");
    assert_eq!(back.glyph('b').unwrap().coverage, [255, 0, 0, 255]);
    assert_eq!(
        back.glyph('z').unwrap().ch,
        '?',
        "missing glyphs fall back to ?"
    );
    assert_eq!(Atlas::parse(b"nope"), Err(AtlasError::Magic));
    for cut in 0..bytes.len() {
        assert!(Atlas::parse(&bytes[..cut]).is_err(), "cut at {cut}");
    }
}

#[test]
fn fonts_draw_and_measure() {
    let font = Font::Atlas(Atlas::parse(&sample_atlas().encode()).unwrap());
    assert_eq!(font.width("bb"), 12);
    assert_eq!(font.cell(), 5, "M falls back to ?");
    let mut px = vec![0u32; 20 * 12];
    let mut cv = Canvas::new(&mut px, 20, 12);
    let end = font.draw(&mut cv, 2, 0, "b", 0xFFFFFF, Rect::new(0, 0, 20, 12));
    assert_eq!(end, 8);
    // Baseline at 9, glyph top at 9 - 7 = 2, left at 2.
    assert_eq!(px[2 * 20 + 2], 0xFFFFFF);
    assert_eq!(px[2 * 20 + 3], 0);
    assert_eq!(px[3 * 20 + 3], 0xFFFFFF);
    // Clipped: nothing outside the clip rectangle changes.
    let mut px2 = vec![0u32; 20 * 12];
    let mut cv = Canvas::new(&mut px2, 20, 12);
    font.draw(&mut cv, 2, 0, "b", 0xFFFFFF, Rect::new(0, 0, 3, 12));
    assert_eq!(px2[3 * 20 + 3], 0);
}

#[test]
fn the_fallback_font_draws_bitmap_glyphs() {
    let f = Font::load(Some(b"garbage"), 16);
    assert!(f.is_fallback());
    assert_eq!(Font::fallback(15).line_height(), 16, "15 px rounds to 2x");
    assert_eq!(Font::fallback(11).line_height(), 8);
    assert_eq!(f.line_height(), 16);
    assert_eq!(f.cell(), 16);
    let mut px = vec![0u32; 16 * 16];
    let mut cv = Canvas::new(&mut px, 16, 16);
    f.draw(&mut cv, 0, 0, "|", 0xFF, Rect::new(0, 0, 16, 16));
    // `|` is column 3-4 in the 8x8 font: rows 0..3 have bits 0x18.
    assert_eq!(px[6], 0xFF);
    assert_eq!(px[0], 0);
    let lit = px.iter().filter(|&&p| p == 0xFF).count();
    assert_eq!(lit, 6 * 2 * 4, "six rows of two bits, scaled 2x");
}

#[test]
fn images_round_trip_and_cover() {
    let img = Image {
        w: 4,
        h: 2,
        px: vec![1, 2, 3, 4, 5, 6, 7, 8],
    };
    assert_eq!(Image::parse(&img.encode()), Some(img.clone()));
    assert_eq!(Image::parse(b"JIM1"), None);
    let mut bad = img.encode();
    bad.truncate(bad.len() - 1);
    assert_eq!(Image::parse(&bad), None);
    // Cover a 2x2 target: crop the middle 2x2 of the 4x2 source.
    let c = img.cover(2, 2);
    assert_eq!(c.px, [2, 3, 6, 7]);
    let big = img.cover(8, 4);
    assert_eq!(big.w * big.h, 32);
    assert_eq!(big.at(0, 0), 1);
}

#[test]
fn canvases_clip_drawing() {
    let mut px = vec![0u32; 4 * 4];
    let mut cv = Canvas::new(&mut px, 4, 4);
    cv.fill(Rect::new(2, 2, 100, 100), 7);
    let icon = Image {
        w: 2,
        h: 1,
        px: vec![0xFF00_00FF, 0x0000_00FF],
    };
    cv.image(&icon, 0, 0, Rect::new(0, 0, 4, 4));
    assert_eq!(px[0], 0xFF, "opaque pixel drawn");
    assert_eq!(px[1], 0, "transparent pixel skipped");
    assert_eq!(px.iter().filter(|&&p| p == 7).count(), 4);
    assert_eq!("x".to_string(), "x");
}

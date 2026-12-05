// SPDX-License-Identifier: MIT OR Apache-2.0
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;
use alloc::string::ToString;
use alloc::vec;

fn sample() -> Node {
    Node::Column(vec![
        Node::Row(vec![
            Node::Button {
                id: 1,
                label: "Save".to_string(),
            },
            Node::Spacer,
            Node::Button {
                id: 2,
                label: "Clear".to_string(),
            },
        ]),
        Node::Input {
            id: 3,
            text: "name".to_string(),
            focused: true,
        },
        Node::Text("two\nlines".to_string()),
        Node::Mono("log line 1\nlog line 2".to_string()),
    ])
}

fn style_with<'a>(t: &'a Theme, f: &'a Font) -> Style<'a> {
    Style {
        theme: t,
        ui: f,
        mono: f,
    }
}

#[test]
fn trees_round_trip_and_bad_input_is_refused() {
    let n = sample();
    let b = encode(&n);
    assert_eq!(decode(&b), Some(n));
    for cut in 0..b.len() {
        assert_eq!(decode(&b[..cut]), None, "cut at {cut}");
    }
    let mut extra = b.clone();
    extra.push(7);
    assert_eq!(decode(&extra), None, "trailing bytes");
    // Too deep.
    let mut deep = Node::Spacer;
    for _ in 0..=MAX_DEPTH + 1 {
        deep = Node::Column(vec![deep]);
    }
    assert_eq!(decode(&encode(&deep)), None);
    assert_eq!(decode(&[9]), None);
}

#[test]
fn clicks_codes_round_trip() {
    assert_eq!(clicked(click_code(42)), Some(42));
    assert_eq!(clicked(u16::from(b'a')), None);
    assert_eq!(clicked(0xF000), None);
}

#[test]
fn layout_places_and_hits() {
    let t = Theme::default();
    let f = Font::fallback(16);
    let s = style_with(&t, &f);
    let area = Rect::new(10, 20, 400, 300);
    let p = layout(&sample(), area, &s);
    // Save at the left, Clear at the right edge of the row.
    let save = p.iter().find(|x| x.id == Some(1)).unwrap().rect;
    let clear = p.iter().find(|x| x.id == Some(2)).unwrap().rect;
    assert_eq!((save.x, save.y), (10, 20));
    assert_eq!(clear.x + clear.w, 410, "the spacer pushed Clear right");
    // The input spans the width; the log takes the height left.
    let input = p.iter().find(|x| x.id == Some(3)).unwrap().rect;
    assert_eq!((input.x, input.w), (10, 400));
    let last = p.last().unwrap().rect;
    assert_eq!(last.y + last.h, 320, "the log fills to the bottom");
    assert_eq!(hit(&sample(), area, &s, save.x + 1, save.y + 1), Some(1));
    assert_eq!(hit(&sample(), area, &s, clear.x + 1, clear.y + 1), Some(2));
    assert_eq!(hit(&sample(), area, &s, last.x + 1, last.y + 1), None);
}

#[test]
fn rendering_uses_the_theme_tokens() {
    let mut t = Theme::default();
    t.set_color(Color::Button, 0x123456);
    t.set_color(Color::Field, 0x0A0B0C);
    let f = Font::fallback(16);
    let s = style_with(&t, &f);
    let (w, h) = (400u32, 300u32);
    let mut px = vec![0u32; (w * h) as usize];
    let area = Rect::new(0, 0, w, h);
    let n = sample();
    render(&n, area, &s, &mut Canvas::new(&mut px, w, h));
    let p = layout(&n, area, &s);
    let save = p.iter().find(|x| x.id == Some(1)).unwrap().rect;
    assert_eq!(px[((save.y + 1) * w + save.x + 1) as usize], 0x123456);
    let input = p.iter().find(|x| x.id == Some(3)).unwrap().rect;
    // Focused: a 2-pixel outline, then the field color.
    assert_eq!(
        px[((input.y) * w + input.x) as usize],
        t.color(Color::FieldFocus)
    );
    assert_eq!(px[((input.y + 3) * w + input.x + 3) as usize], 0x0A0B0C);
    // Text is drawn: some pixel has the text color.
    assert!(px.contains(&t.color(Color::Text)));
}

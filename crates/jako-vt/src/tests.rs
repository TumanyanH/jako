// SPDX-License-Identifier: GPL-2.0-only
use super::*;
use alloc::string::ToString;

fn term(cols: u16, rows: u16, input: &str) -> Term {
    let mut t = Term::new(cols, rows);
    t.feed(input.as_bytes());
    t
}

#[test]
fn text_wraps_and_scrolls() {
    let t = term(5, 3, "hello world\r\nabc\r\nxyz");
    // "hello" fills row 0, " worl" row 1, "d" row 2, then two line feeds
    // scroll the first two rows off.
    assert_eq!(t.text(), "d\nabc\nxyz\n");
    assert_eq!(t.cursor(), Some((3, 2)));
}

#[test]
fn the_last_column_waits_before_wrapping() {
    let mut t = term(4, 2, "abcd");
    assert_eq!(t.cursor(), Some((3, 0)));
    // A carriage return there must not leave a blank line.
    t.feed(b"\r\nx");
    assert_eq!(t.text(), "abcd\nx\n");
}

#[test]
fn cursor_movement_and_erasing() {
    let t = term(
        10,
        3,
        "0123456789\x1b[2;3Hab\x1b[1;5H\x1b[K\x1b[3;1Hzz\x1b[1D\x1b[1K",
    );
    assert_eq!(t.text(), "0123\n  ab\n\n");
    let t = term(6, 3, "aaaaaa\r\nbbbbbb\r\ncccccc\x1b[2;3H\x1b[J");
    assert_eq!(t.text(), "aaaaaa\nbb\n\n");
    let t = term(6, 3, "aaaaaa\r\nbbbbbb\r\ncccccc\x1b[2;3H\x1b[1J");
    assert_eq!(t.text(), "\n   bbb\ncccccc\n");
    let t = term(6, 2, "abcdef\x1b[2J");
    assert_eq!(t.text(), "\n\n");
}

#[test]
fn insert_and_delete_characters_and_lines() {
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[2@");
    assert_eq!(t.line(0), "a  bcd");
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[2P");
    assert_eq!(t.line(0), "adef");
    let t = term(6, 1, "abcdef\x1b[1;2H\x1b[3X");
    assert_eq!(t.line(0), "a   ef");
    let t = term(3, 4, "a\r\nb\r\nc\r\nd\x1b[2;1H\x1b[L");
    assert_eq!(t.text(), "a\n\nb\nc\n");
    let t = term(3, 4, "a\r\nb\r\nc\r\nd\x1b[2;1H\x1b[2M");
    assert_eq!(t.text(), "a\nd\n\n\n");
    // Insert mode.
    let t = term(6, 1, "abc\x1b[1;1H\x1b[4hxy\x1b[4lz");
    assert_eq!(t.line(0), "xyzbc");
}

#[test]
fn scroll_regions() {
    // Rows 2..3 scroll; rows 1 and 4 stay.
    let mut t = term(4, 4, "top\r\nr1\r\nr2\r\nbot\x1b[2;3r");
    assert_eq!(t.cursor(), Some((0, 0)));
    t.feed(b"\x1b[3;1H\n");
    assert_eq!(t.text(), "top\nr2\n\nbot\n");
    // Reverse index at the region's top scrolls it down.
    t.feed(b"\x1b[2;1H\x1bM");
    assert_eq!(t.text(), "top\n\nr2\nbot\n");
    // SU and SD.
    t.feed(b"\x1b[2;1Hx\x1b[S");
    assert_eq!(t.text(), "top\nr2\n\nbot\n");
    t.feed(b"\x1b[T");
    assert_eq!(t.text(), "top\n\nr2\nbot\n");
}

#[test]
fn origin_mode_moves_within_the_region() {
    let t = term(4, 5, "\x1b[2;4r\x1b[?6h\x1b[1;1Hx\x1b[9;1Hy");
    assert_eq!(t.text(), "\nx\n\ny\n\n");
}

#[test]
fn colours_and_attributes() {
    let t = term(
        20,
        1,
        "\x1b[1;31ma\x1b[0;42mb\x1b[38;5;200mc\x1b[48;2;1;2;3md\x1b[38:2::9:8:7me\x1b[7;4mf\x1b[24;27;39;49mg\x1b[95;103mh",
    );
    let c = |x| t.cell(x, 0);
    assert_eq!((c(0).fg, c(0).attrs), (Color::Indexed(1), attr::BOLD));
    assert_eq!(
        (c(1).fg, c(1).bg, c(1).attrs),
        (Color::Default, Color::Indexed(2), 0)
    );
    assert_eq!(c(2).fg, Color::Indexed(200));
    assert_eq!(c(3).bg, Color::Rgb(1, 2, 3));
    assert_eq!(c(4).fg, Color::Rgb(9, 8, 7));
    assert_eq!(c(5).attrs, attr::REVERSE | attr::UNDERLINE);
    assert_eq!(
        (c(6).fg, c(6).bg, c(6).attrs),
        (Color::Default, Color::Default, 0)
    );
    assert_eq!((c(7).fg, c(7).bg), (Color::Indexed(13), Color::Indexed(11)));
}

#[test]
fn erasing_uses_the_background_colour() {
    let t = term(4, 1, "\x1b[44m\x1b[2J");
    assert_eq!(t.cell(3, 0).bg, Color::Indexed(4));
}

#[test]
fn the_alternate_screen_keeps_the_main_one() {
    let mut t = term(5, 2, "shell\r\n$ \x1b[?1049h");
    assert!(t.alternate());
    assert_eq!(t.text(), "\n\n");
    t.feed(b"\x1b[1;1Hnvim");
    assert_eq!(t.line(0), "nvim");
    t.feed(b"\x1b[?1049l");
    assert!(!t.alternate());
    assert_eq!(t.text(), "shell\n$\n");
    assert_eq!(t.cursor(), Some((2, 1)));
}

#[test]
fn save_and_restore_cursor() {
    let t = term(6, 2, "ab\x1b7\x1b[2;5Hx\x1b8c\x1b[s\x1b[1;1H\x1b[uz");
    assert_eq!(t.text(), "abcz\n    x\n");
}

#[test]
fn tabs() {
    let t = term(20, 1, "a\tb\tc");
    assert_eq!(t.line(0), "a       b       c");
    let t = term(20, 1, "\x1b[3G\x1bH\x1b[1G\tx\x1b[3g");
    assert_eq!(t.line(0), "  x");
}

#[test]
fn reports() {
    let mut t = term(10, 5, "\x1b[3;4H\x1b[6n\x1b[c\x1b[5n\x1b[18t");
    assert_eq!(
        t.take_replies(),
        b"\x1b[3;4R\x1b[?62;22c\x1b[0n\x1b[8;5;10t".to_vec()
    );
    assert!(t.take_replies().is_empty());
}

#[test]
fn utf8_and_line_drawing() {
    let t = term(10, 1, "é→\u{1F600}\x1b(0lqk\x1b(Bq");
    assert_eq!(t.line(0), "é→\u{1F600}┌─┐q");
    // A broken sequence shows as one replacement character.
    let t = term(4, 1, "\u{0}a\u{FFFD}");
    assert_eq!(t.line(0).chars().filter(|&c| c == '\u{FFFD}').count(), 1);
    let mut t = Term::new(4, 1);
    t.feed(&[0xE2, 0x82, b'x']);
    assert_eq!(t.line(0), "\u{FFFD}x");
}

#[test]
fn strings_are_consumed_and_titles_kept() {
    let t = term(
        10,
        1,
        "\x1b]0;my title\x07a\x1b]2;other\x1b\\b\x1bPq#0;1\x1b\\c\x1b_x\x1b\\d",
    );
    assert_eq!(t.title(), "other");
    assert_eq!(t.line(0), "abcd");
}

#[test]
fn modes_programs_set() {
    let t = term(4, 1, "\x1b[?1h\x1b[?25l\x1b[?2004h\x1b[?1000h");
    assert_eq!(t.cursor(), None);
    assert!(t.bracketed_paste());
    assert_eq!(t.mouse_mode(), 1000);
    assert_eq!(t.key(Key::Up, Mods::default()), b"\x1bOA");
    assert_eq!(t.paste("a\nb"), b"\x1b[200~a\rb\x1b[201~");
    let t = term(4, 1, "\x1b[?1h\x1b[!p");
    assert_eq!(t.key(Key::Up, Mods::default()), b"\x1b[A");
}

#[test]
fn keys() {
    let t = Term::new(4, 1);
    let none = Mods::default();
    let ctrl = Mods { ctrl: true, ..none };
    let alt = Mods { alt: true, ..none };
    let shift = Mods {
        shift: true,
        ..none
    };
    assert_eq!(t.key(Key::Char('a'), none), b"a");
    assert_eq!(t.key(Key::Char('é'), none), "é".as_bytes());
    assert_eq!(t.key(Key::Char('c'), ctrl), [3]);
    assert_eq!(t.key(Key::Char('['), ctrl), [0x1b]);
    assert_eq!(t.key(Key::Char(' '), ctrl), [0]);
    assert_eq!(t.key(Key::Char('x'), alt), b"\x1bx");
    assert_eq!(t.key(Key::Enter, none), b"\r");
    assert_eq!(t.key(Key::Backspace, none), [0x7f]);
    assert_eq!(t.key(Key::Left, none), b"\x1b[D");
    assert_eq!(t.key(Key::Right, ctrl), b"\x1b[1;5C");
    assert_eq!(t.key(Key::Home, none), b"\x1b[H");
    assert_eq!(t.key(Key::Delete, none), b"\x1b[3~");
    assert_eq!(t.key(Key::PageDown, shift), b"\x1b[6;2~");
    assert_eq!(t.key(Key::F(1), none), b"\x1bOP");
    assert_eq!(t.key(Key::F(10), none), b"\x1b[21~");
    assert_eq!(t.key(Key::BackTab, none), b"\x1b[Z");
}

#[test]
fn resizing_keeps_the_cursor_row() {
    let mut t = term(6, 4, "a\r\nb\r\nc\r\nd");
    t.resize(3, 2);
    assert_eq!(t.text(), "c\nd\n");
    assert_eq!(t.cursor(), Some((1, 1)));
    t.resize(5, 3);
    assert_eq!(t.text(), "c\nd\n\n");
    t.feed(b"\x1b[3;1Hxxxxxxx");
    assert_eq!(t.text(), "d\nxxxxx\nxx\n");
}

#[test]
fn repeat_and_reset() {
    let mut t = term(8, 2, "ab\x1b[3b");
    assert_eq!(t.line(0), "abbbb");
    t.feed(b"\x1b[31m\x1bc");
    assert_eq!(t.text(), "\n\n");
    t.feed(b"x");
    assert_eq!(t.cell(0, 0).fg, Color::Default);
}

#[test]
fn garbage_never_panics() {
    // Every byte, in a seeded random stream, on several sizes.
    let mut s: u64 = 0x1234_5678;
    for (cols, rows) in [(1, 1), (2, 3), (80, 24)] {
        let mut t = Term::new(cols, rows);
        for _ in 0..200_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            // Mostly escape sequence bytes, so sequences get exercised.
            let b = match s % 8 {
                0 => 0x1b,
                1 => b'[',
                2 => b"0123456789;:?"[(s >> 8) as usize % 13],
                _ => (s >> 16) as u8,
            };
            t.feed(&[b]);
            if s.is_multiple_of(5000) {
                t.resize((s >> 20) as u16 % 90, (s >> 30) as u16 % 30);
            }
        }
        let _ = t.text().to_string();
        assert!(t.cursor().is_none_or(|(x, y)| x < t.cols() && y < t.rows()));
    }
}

#[test]
fn the_wire_carries_only_changed_rows() {
    use crate::wire::{Screen, updates};
    let mut t = term(
        10,
        4,
        "\x1b[31mred\x1b[0m plain\r\n\x1b[44mblue\x1b[0m\r\nééé",
    );
    let mut sent = Screen::new(1, 1);
    let mut shown = Screen::new(1, 1);
    let ups = updates(&t, &mut sent, 1 << 16);
    assert_eq!(ups.len(), 1);
    let changed = shown.apply(&ups[0]).unwrap();
    assert_eq!(changed, vec![0, 1, 2, 3]);
    assert_eq!(shown, sent);
    for y in 0..4 {
        for x in 0..10 {
            assert_eq!(shown.cell(x, y), t.cell(x, y));
        }
    }
    assert_eq!(shown.cursor, Some((3, 2)));
    // Nothing changed: nothing to send.
    assert!(updates(&t, &mut sent, 1 << 16).is_empty());
    // One row and the cursor.
    t.feed(b"\x1b[4;1Hx");
    let ups = updates(&t, &mut sent, 1 << 16);
    assert_eq!(ups.len(), 1);
    assert_eq!(shown.apply(&ups[0]).unwrap(), vec![2, 3]);
    assert_eq!(shown, sent);
    // Only the cursor moved, then hid.
    t.feed(b"\x1b[1;1H");
    let ups = updates(&t, &mut sent, 1 << 16);
    assert_eq!(ups[0].len(), crate::wire::HEADER);
    assert_eq!(shown.apply(&ups[0]).unwrap(), vec![0, 3]);
    t.feed(b"\x1b[?25l");
    let ups = updates(&t, &mut sent, 1 << 16);
    shown.apply(&ups[0]).unwrap();
    assert_eq!(shown.cursor, None);
    // A small limit splits rows over several updates.
    t.resize(20, 6);
    t.feed(b"\x1b[2Jabcdefghij\r\nklmnop");
    let ups = updates(&t, &mut sent, 40);
    assert!(ups.len() > 2);
    for u in &ups {
        shown.apply(u).unwrap();
    }
    assert_eq!(shown, sent);
    assert_eq!((shown.cols, shown.rows), (20, 6));
    assert_eq!(shown.cell(2, 1).ch, 'm');
}

#[test]
fn a_malformed_update_changes_nothing() {
    use crate::wire::{Screen, updates};
    let t = term(4, 2, "ab\r\ncd");
    let mut sent = Screen::new(1, 1);
    let up = updates(&t, &mut sent, 1 << 16).remove(0);
    let mut shown = Screen::new(1, 1);
    for cut in 0..up.len() {
        let before = shown.clone();
        if cut >= crate::wire::HEADER && shown.apply(&up[..cut]).is_some() {
            // A cut at a row's end is a valid update of fewer rows.
            shown = before;
            continue;
        }
        assert_eq!(shown, before);
    }
    let mut bad = up.clone();
    bad[9] = 9; // a row past the bottom
    assert!(shown.apply(&bad).is_none());
    assert!(shown.apply(&up).is_some());
}

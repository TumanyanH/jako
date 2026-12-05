// SPDX-License-Identifier: GPL-2.0-only
use super::*;
use alloc::vec;

fn drain(t: &mut Tty) -> Vec<u8> {
    let n = t.master_pending();
    t.master_read(n)
}

fn read_all(t: &mut Tty, n: usize) -> Option<Vec<u8>> {
    match t.read_ready(n) {
        Ready::Now(k) => Some(t.read(k)),
        Ready::Wait { .. } => None,
    }
}

#[test]
fn canonical_mode_reads_whole_lines_with_echo() {
    let mut t = Tty::new();
    assert!(t.input(b"ls -l").is_empty());
    assert_eq!(read_all(&mut t, 100), None, "no line yet");
    t.input(b"\r");
    assert_eq!(drain(&mut t), b"ls -l\r\n", "echo maps the newline (ONLCR)");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"ls -l\n", "ICRNL");
    assert_eq!(read_all(&mut t, 100), None);
}

#[test]
fn a_read_stops_at_the_end_of_a_line() {
    let mut t = Tty::new();
    t.input(b"one\ntwo\n");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"one\n");
    assert_eq!(read_all(&mut t, 2).unwrap(), b"tw");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"o\n");
}

#[test]
fn erase_word_erase_and_kill_edit_the_line() {
    let mut t = Tty::new();
    t.input(b"helo\x7f\x7flo wor ld\x17\x17x\n");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"helo x\n");
    drain(&mut t);
    t.input(b"garbage\x15ok\n");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"ok\n");
    // Erasing echoes backspace, space, backspace.
    drain(&mut t);
    t.input(b"ab\x7f");
    assert_eq!(drain(&mut t), b"ab\x08 \x08");
}

#[test]
fn erase_removes_a_whole_utf8_character() {
    let mut t = Tty::new();
    t.input("aé\x7f\n".as_bytes());
    assert_eq!(read_all(&mut t, 100).unwrap(), b"a\n");
}

#[test]
fn ctrl_d_ends_a_line_without_newline_and_alone_is_end_of_file() {
    let mut t = Tty::new();
    t.input(b"abc\x04");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"abc");
    assert_eq!(read_all(&mut t, 100), None);
    t.input(b"\x04");
    assert_eq!(read_all(&mut t, 100).unwrap(), b"", "end of file");
    assert_eq!(read_all(&mut t, 100), None, "used up");
}

#[test]
fn signal_characters_raise_and_flush() {
    let mut t = Tty::new();
    assert_eq!(t.input(b"half\x03"), vec![Raise::Int]);
    assert_eq!(drain(&mut t), b"half^C");
    t.input(b"\n");
    assert_eq!(
        read_all(&mut t, 100).unwrap(),
        b"\n",
        "the half line was flushed"
    );
    assert_eq!(t.input(b"\x1a\x1c"), vec![Raise::Tstp, Raise::Quit]);
    assert_eq!(Raise::Tstp.signal(), 20);
    let mut raw = t.termios;
    raw.lflag &= !lflag::ISIG;
    t.set_termios(raw);
    assert!(t.input(b"\x03").is_empty());
}

#[test]
fn raw_mode_follows_vmin_and_vtime() {
    let mut t = Tty::new();
    let mut r = t.termios;
    r.lflag &= !(lflag::ICANON | lflag::ECHO | lflag::ISIG);
    r.iflag &= !iflag::ICRNL;
    r.cc[cc::VMIN] = 3;
    r.cc[cc::VTIME] = 0;
    t.set_termios(r);
    t.input(b"\rx");
    assert_eq!(drain(&mut t), b"", "no echo");
    assert_eq!(t.read_ready(10), Ready::Wait { timeout_ds: 0 });
    t.input(b"\x03");
    assert_eq!(t.read_ready(10), Ready::Now(3));
    assert_eq!(t.read(3), b"\rx\x03");
    // A read of fewer bytes than VMIN needs only those.
    t.input(b"a");
    assert_eq!(t.read_ready(1), Ready::Now(1));
    t.read(1);
    // VMIN 0, VTIME 0: polling.
    r.cc[cc::VMIN] = 0;
    t.set_termios(r);
    assert_eq!(t.read_ready(10), Ready::Now(0));
    // VMIN 0, VTIME 5: wait up to half a second.
    r.cc[cc::VTIME] = 5;
    t.set_termios(r);
    assert_eq!(t.read_ready(10), Ready::Wait { timeout_ds: 5 });
}

#[test]
fn switching_modes_keeps_typed_input() {
    let mut t = Tty::new();
    t.input(b"done\npart");
    let mut r = t.termios;
    r.lflag &= !lflag::ICANON;
    t.set_termios(r);
    assert_eq!(read_all(&mut t, 100).unwrap(), b"done\npart");
}

#[test]
fn output_maps_newlines_unless_raw() {
    let mut t = Tty::new();
    assert_eq!(t.output(b"a\nb"), 3);
    assert_eq!(drain(&mut t), b"a\r\nb");
    let mut r = t.termios;
    r.oflag &= !oflag::OPOST;
    t.set_termios(r);
    t.output(b"a\nb");
    assert_eq!(drain(&mut t), b"a\nb");
}

#[test]
fn control_characters_echo_as_caret() {
    let mut t = Tty::new();
    t.input(b"\x01\t");
    assert_eq!(drain(&mut t), b"^A\t");
    // Erasing one takes back both columns.
    t.input(b"\x7f\x7f");
    assert_eq!(drain(&mut t), b"\x08 \x08\x08 \x08\x08 \x08");
}

#[test]
fn literal_next_takes_a_special_character() {
    let mut t = Tty::new();
    assert!(t.input(b"\x16\x03\n").is_empty());
    assert_eq!(read_all(&mut t, 100).unwrap(), b"\x03\n");
}

#[test]
fn termios_and_winsize_round_trip() {
    let t = Termios::default();
    let b = t.encode();
    assert_eq!(b.len(), 36);
    assert_eq!(Termios::decode(&b), Some(t));
    assert_eq!(Termios::decode(&b[..20]), None);
    let w = Winsize {
        rows: 50,
        cols: 132,
        xpixel: 0,
        ypixel: 0,
    };
    assert_eq!(Winsize::decode(&w.encode()), Some(w));
    assert_eq!(&w.encode()[..4], &[50, 0, 132, 0]);
}

#[test]
fn input_is_bounded() {
    let mut t = Tty::new();
    let big = vec![b'x'; BUFFER + 100];
    t.input(&big);
    assert_eq!(t.input_room(), 0);
    let out = vec![b'y'; BUFFER * 2];
    let n = t.output(&out);
    assert!(n < BUFFER, "output stops when the master side is full: {n}");
}

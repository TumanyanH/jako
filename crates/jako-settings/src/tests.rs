// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;

const FILE: &str =
    "# Desktop settings\ntheme = \"jako-light\"  # chosen in Settings\nclock=hidden\n";

#[test]
fn get_reads_quoted_and_bare_values_and_ignores_comments() {
    assert_eq!(get(FILE, "theme"), Some("jako-light"));
    assert_eq!(get(FILE, "clock"), Some("hidden"));
    assert_eq!(get(FILE, "missing"), None);
    assert_eq!(get("# theme = x\n", "theme"), None);
    assert_eq!(
        get("theme = a\ntheme = b\n", "theme"),
        Some("b"),
        "the last wins"
    );
}

#[test]
fn value_falls_back_to_the_default() {
    let theme = setting("theme").unwrap();
    assert_eq!(value(None, theme), "jako-dark");
    assert_eq!(value(Some("clock = hidden\n"), theme), "jako-dark");
    assert_eq!(value(Some(FILE), theme), "jako-light");
}

#[test]
fn set_replaces_in_place_and_keeps_the_rest() {
    let t = set(FILE, "theme", "jako-dark");
    assert_eq!(
        t,
        "# Desktop settings\ntheme = \"jako-dark\"\nclock=hidden\n"
    );
    let t = set(&t, "new", "x");
    assert!(t.ends_with("new = \"x\"\n"));
    assert_eq!(set("", "theme", "a"), "theme = \"a\"\n");
    // Duplicates collapse into the first.
    assert_eq!(set("a = 1\nb = 2\na = 3\n", "a", "9"), "a = \"9\"\nb = 2\n");
}

#[test]
fn values_must_be_plain() {
    assert!(value_ok("jako-light"));
    assert!(value_ok("two words"));
    assert!(!value_ok(""));
    assert!(!value_ok("a\"b"));
    assert!(!value_ok("a#b"));
    assert!(!value_ok("line\nbreak"));
}

#[test]
fn history_names_sort_and_parse() {
    assert_eq!(history_of(DESKTOP_FILE), "history/jako_desktop.conf");
    assert_eq!(version_name(7), "0007");
    assert_eq!(version_name(1234), "1234");
    assert_eq!(parse_version("0042"), Some(42));
    assert_eq!(parse_version("42"), None);
    assert_eq!(parse_version("00a2"), None);
    assert_eq!(
        versions(["0003", "x", "0001", "0010"].into_iter()),
        alloc::vec![1, 3, 10]
    );
}

#[test]
fn every_setting_has_a_valid_default() {
    for s in DESKTOP {
        assert!(value_ok(s.default), "{}", s.key);
        if let Kind::Choice(c) = s.kind {
            assert!(c.contains(&s.default), "{}", s.key);
        }
    }
}

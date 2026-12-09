// SPDX-License-Identifier: MIT OR Apache-2.0
//! Themes for the Jako desktop (ARCHITECTURE §16, ROADMAP U1).
//!
//! The contract:
//! - **Code names tokens and slots, never files.** A token is a color or a
//!   size ([`Color`], [`Size`]). A slot is a named asset (`font/ui`,
//!   `wallpaper/default`, `icon/app/<id>`, ...), see [`SLOTS`].
//! - **Every token has a default and every slot a generated fallback**, so
//!   a theme with no assets, or a broken theme file, still renders.
//! - **A theme is data:** a directory with a `theme.toml` ([`Theme::parse`])
//!   and the files its slots name, relative to it.
//! - **Additive:** unknown tokens and slots are reported as warnings, never
//!   errors, so a theme written for a newer desktop still loads.
//!
//! The crate also holds what drawing a theme needs and what can be tested
//! on the host: the font atlas format ([`font`]), a glyph rasterizer
//! ([`raster`], used by `cargo xtask` to bake atlases), the image format
//! ([`image`]), the fallback bitmap font ([`bitmap`]) and a canvas
//! ([`draw`]).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bitmap;
pub mod draw;
pub mod font;
pub mod image;
pub mod raster;
pub mod toml;

#[cfg(test)]
mod tests;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Where installed themes live in the OS image.
pub const THEMES_DIR: &str = "share/themes";
/// The same directory in the native namespace (M10).
pub const THEMES_PATH: &str = "/os/share/themes";
/// The theme used when none is chosen.
pub const DEFAULT_THEME: &str = "jako-dark";
/// The theme file in a theme directory.
pub const THEME_FILE: &str = "theme.toml";

macro_rules! tokens {
    ($(#[$m:meta])* $name:ident: $ty:ty { $($(#[$vm:meta])* $v:ident = $key:literal => $default:expr,)* }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub enum $name { $($(#[$vm])* $v,)* }
        impl $name {
            /// Every token, in order.
            pub const ALL: &'static [$name] = &[$($name::$v,)*];
            /// The token's key in `theme.toml`.
            pub const fn key(self) -> &'static str {
                match self { $($name::$v => $key,)* }
            }
            /// The value used when a theme doesn't set it.
            pub const fn default_value(self) -> $ty {
                match self { $($name::$v => $default,)* }
            }
            /// The token for a key.
            pub fn from_key(k: &str) -> Option<$name> {
                Self::ALL.iter().copied().find(|t| t.key() == k)
            }
        }
    };
}

tokens! {
    /// Color tokens (`[color]`, values `"#rrggbb"`). Colors are `0x00RRGGBB`.
    Color: u32 {
        /// The desktop behind the windows (the top of its gradient).
        Desktop = "desktop" => 0x0020_3048,
        /// The bottom of the desktop gradient (the `wallpaper/default`
        /// fallback).
        Desktop2 = "desktop-2" => 0x0020_3048,
        /// The status bar.
        Bar = "bar" => 0x0010_1820,
        /// Text on the status bar.
        BarText = "bar-text" => 0x00C0_C8D0,
        /// A window's body.
        Surface = "surface" => 0x000C_0C10,
        /// Text in a window's body.
        Text = "text" => 0x00D0_E8D0,
        /// The focused window's title bar.
        Accent = "accent" => 0x0030_60C0,
        /// Text on the focused title bar.
        AccentText = "accent-text" => 0x00C0_C8D0,
        /// An unfocused title bar.
        Title = "title" => 0x0050_5860,
        /// Text on an unfocused title bar.
        TitleText = "title-text" => 0x00C0_C8D0,
        /// Window borders.
        Border = "border" => 0x0080_8890,
        /// A button's face (U3).
        Button = "button" => 0x0050_5860,
        /// A button's label.
        ButtonText = "button-text" => 0x00F0_F0F0,
        /// A text field's background.
        Field = "field" => 0x0018_1C24,
        /// A focused text field's outline.
        FieldFocus = "field-focus" => 0x0030_60C0,
    }
}

tokens! {
    /// Size tokens (`[size]`, integer pixels).
    Size: i32 {
        /// Status bar height.
        Bar = "bar" => 24,
        /// Space between windows and around them.
        Pad = "pad" => 8,
        /// Title bar height.
        Title = "title" => 20,
        /// Space between a window's body edge and its text.
        Inset = "inset" => 4,
        /// Border width.
        Border = "border" => 1,
        /// Pixel size the `font/ui` slot is baked at.
        FontUi = "font-ui" => 15,
        /// Pixel size the `font/mono` slot is baked at.
        FontMono = "font-mono" => 15,
    }
}

/// What a slot holds, which decides how `cargo xtask` converts its source
/// file and what the fallback is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotKind {
    /// A TrueType font, baked into a [`font`] atlas. Fallback: the 8x8
    /// [`bitmap`] font.
    Font,
    /// A raster image (PNG in the source tree), converted to [`image`].
    /// Fallback: drawn from color tokens.
    Image,
}

/// The fixed slots. `icon/<group>/<name>` slots are open-ended and are
/// [`SlotKind::Image`]; see [`slot_kind`].
pub const SLOTS: &[(&str, SlotKind)] = &[
    ("font/ui", SlotKind::Font),
    ("font/mono", SlotKind::Font),
    ("wallpaper/default", SlotKind::Image),
    ("cursor/default", SlotKind::Image),
];

/// The icon groups (ARCHITECTURE §16).
pub const ICON_GROUPS: &[&str] = &["app", "action", "mime", "status"];

/// What a slot name holds, or `None` if it is not a known slot.
pub fn slot_kind(name: &str) -> Option<SlotKind> {
    if let Some((_, k)) = SLOTS.iter().find(|(n, _)| *n == name) {
        return Some(*k);
    }
    let rest = name.strip_prefix("icon/")?;
    let (group, id) = rest.split_once('/')?;
    let ok = ICON_GROUPS.contains(&group)
        && !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then_some(SlotKind::Image)
}

/// A problem in a theme file. The theme still loads, with defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// 1-based line number (0 for the whole file).
    pub line: usize,
    /// What is wrong.
    pub what: String,
}

/// A parsed theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Display name.
    pub name: String,
    colors: Vec<u32>,
    sizes: Vec<i32>,
    /// Slot name → file path relative to the theme directory.
    pub slots: BTreeMap<String, String>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: String::from("Default"),
            colors: Color::ALL.iter().map(|c| c.default_value()).collect(),
            sizes: Size::ALL.iter().map(|s| s.default_value()).collect(),
            slots: BTreeMap::new(),
        }
    }
}

/// Parse `"#rrggbb"`.
pub fn parse_color(s: &str) -> Option<u32> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// Upper bound for size tokens: nothing in a theme is bigger than a screen.
pub const MAX_SIZE: i32 = 4096;

impl Theme {
    /// Parse an installed `theme.toml`. Never fails: problems become
    /// warnings and the affected tokens keep their defaults.
    pub fn parse(text: &str) -> (Theme, Vec<Warning>) {
        Self::parse_with(text, false)
    }

    /// Parse a theme in the source tree (`assets/themes/<name>`), whose
    /// slots may name shared files outside the theme directory with `..`
    /// (fonts in `assets/fonts`). `cargo xtask` converts them into the
    /// installed theme, whose slot paths never leave it.
    pub fn parse_source(text: &str) -> (Theme, Vec<Warning>) {
        Self::parse_with(text, true)
    }

    fn parse_with(text: &str, allow_parent: bool) -> (Theme, Vec<Warning>) {
        let mut t = Theme::default();
        let mut warnings = Vec::new();
        let (entries, errors) = toml::parse(text);
        for e in errors {
            warnings.push(Warning {
                line: e.line,
                what: String::from(e.what),
            });
        }
        let mut warn = |line: usize, what: String| warnings.push(Warning { line, what });
        for e in entries {
            let line = e.line;
            match (e.table.as_str(), &e.value) {
                ("", toml::Value::Str(s)) if e.key == "name" => t.name = s.clone(),
                ("color", toml::Value::Str(s)) => match Color::from_key(&e.key) {
                    Some(c) => match parse_color(s) {
                        Some(v) => t.set_color(c, v),
                        None => warn(line, format!("color.{}: expected \"#rrggbb\"", e.key)),
                    },
                    None => warn(line, format!("unknown color token `{}`", e.key)),
                },
                ("size", toml::Value::Int(v)) => match Size::from_key(&e.key) {
                    Some(s) if (0..=i64::from(MAX_SIZE)).contains(v) => t.set_size(s, *v as i32),
                    Some(_) => warn(line, format!("size.{}: out of range", e.key)),
                    None => warn(line, format!("unknown size token `{}`", e.key)),
                },
                ("slots", toml::Value::Str(path)) => {
                    if slot_kind(&e.key).is_none() {
                        warn(line, format!("unknown slot `{}`", e.key));
                    } else if !(relative_path_ok(path)
                        || allow_parent && relative_path_ok(&path.replace("../", "")))
                    {
                        warn(line, format!("slot `{}`: path must be relative", e.key));
                    } else {
                        t.slots.insert(e.key.clone(), path.clone());
                    }
                }
                (table, _) => warn(line, format!("unexpected `{}` in [{}]", e.key, table)),
            }
        }
        warnings.sort_by_key(|w| w.line);
        (t, warnings)
    }

    /// A color token.
    pub fn color(&self, c: Color) -> u32 {
        self.colors
            .get(c as usize)
            .copied()
            .unwrap_or(c.default_value())
    }

    /// Set a color token.
    pub fn set_color(&mut self, c: Color, v: u32) {
        if let Some(slot) = self.colors.get_mut(c as usize) {
            *slot = v & 0x00FF_FFFF;
        }
    }

    /// A size token.
    pub fn size(&self, s: Size) -> i32 {
        self.sizes
            .get(s as usize)
            .copied()
            .unwrap_or(s.default_value())
    }

    /// A size token as `u32` (sizes are never negative).
    pub fn px(&self, s: Size) -> u32 {
        self.size(s).max(0) as u32
    }

    /// Set a size token.
    pub fn set_size(&mut self, s: Size, v: i32) {
        if let Some(slot) = self.sizes.get_mut(s as usize) {
            *slot = v.clamp(0, MAX_SIZE);
        }
    }

    /// The file a slot names, relative to the theme directory.
    pub fn slot(&self, name: &str) -> Option<&str> {
        self.slots.get(name).map(String::as_str)
    }

    /// The canonical `theme.toml` for this theme: every token, set or not,
    /// and the slots. Parsing it gives the same theme.
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str("# SPDX-License-Identifier: MIT OR Apache-2.0\n");
        out.push_str(&format!("name = {}\n\n[color]\n", toml::quote(&self.name)));
        for c in Color::ALL {
            out.push_str(&format!("{} = \"#{:06x}\"\n", c.key(), self.color(*c)));
        }
        out.push_str("\n[size]\n");
        for s in Size::ALL {
            out.push_str(&format!("{} = {}\n", s.key(), self.size(*s)));
        }
        out.push_str("\n[slots]\n");
        for (k, v) in &self.slots {
            out.push_str(&format!("{} = {}\n", toml::quote(k), toml::quote(v)));
        }
        out
    }
}

/// A slot path may not leave its theme directory.
pub fn relative_path_ok(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

/// A theme directory name: what `theme=` and `/cfg` name.
pub fn theme_name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

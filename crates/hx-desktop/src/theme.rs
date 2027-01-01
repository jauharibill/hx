//! The desktop palette, ported 1:1 from `assets/desktop/app.css` (`--bg`,
//! `--side`, ...), so the native window looks like the web one.

use gpui_kit::{rgb, Hsla};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn next(self) -> Self {
        match self {
            ThemePref::System => ThemePref::Light,
            ThemePref::Light => ThemePref::Dark,
            ThemePref::Dark => ThemePref::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemePref::System => "Theme: system",
            ThemePref::Light => "Theme: light",
            ThemePref::Dark => "Theme: dark",
        }
    }
}

/// One resolved palette. Field names follow the CSS variables.
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    pub side: Hsla,
    pub side_hover: Hsla,
    pub raise: Hsla,
    pub line: Hsla,
    pub fg: Hsla,
    pub soft: Hsla,
    pub key: Hsla,
    pub onkey: Hsla,
    pub onkeysoft: Hsla,
    pub red: Hsla,
    pub add: Hsla,
    pub del: Hsla,
}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

impl Palette {
    pub fn light() -> Self {
        Palette {
            bg: c(0xffffff),
            side: c(0xd3d5d9),
            side_hover: c(0xc4c7cc),
            raise: c(0xf0f0f2),
            line: c(0xc3c6cc),
            fg: c(0x14161a),
            soft: c(0x4b5059),
            key: c(0x14161a),
            onkey: c(0xffffff),
            onkeysoft: c(0xc5c8ce),
            red: c(0xa8201a),
            add: c(0xdcefdf),
            del: c(0xf8dfdd),
        }
    }

    pub fn dark() -> Self {
        Palette {
            bg: c(0x14161a),
            side: c(0x1d2025),
            side_hover: c(0x2a2e35),
            raise: c(0x22262c),
            line: c(0x363b44),
            fg: c(0xeceef1),
            soft: c(0xa4aab4),
            key: c(0xb9bcc1),
            onkey: c(0x14161a),
            onkeysoft: c(0x3c4048),
            red: c(0xff9b92),
            add: c(0x1d3526),
            del: c(0x41211f),
        }
    }

    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

pub const SANS: &str = "Geist";
pub const MONO: &str = "Geist Mono";
pub const SERIF: &str = "Niphra Serif";

/// The web UI's fonts as static TTF instances (the variable WOFF2 files the
/// page uses, cut at the weights the design needs; same SIL OFL licences).
pub fn font_bytes() -> Vec<std::borrow::Cow<'static, [u8]>> {
    macro_rules! f {
        ($n:literal) => {
            std::borrow::Cow::Borrowed(include_bytes!(concat!("../../../assets/desktop/fonts/static/", $n)).as_slice())
        };
    }
    vec![
        f!("geist-400.ttf"),
        f!("geist-500.ttf"),
        f!("geist-600.ttf"),
        f!("geist-mono-400.ttf"),
        f!("geist-mono-600.ttf"),
        f!("niphra-serif-400.ttf"),
    ]
}

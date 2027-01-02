//! The web UI, compiled into the binary: no build step, nothing fetched.

pub const INDEX_HTML: &str = include_str!("../../../../assets/desktop/index.html");
pub const APP_CSS: &str = include_str!("../../../../assets/desktop/app.css");
pub const APP_JS: &str = include_str!("../../../../assets/desktop/app.js");
pub const HELIX_SVG: &str = include_str!("../../../../assets/desktop/helix.svg");

/// Bundled fonts by file name (SIL OFL; licence texts sit next to them).
pub fn font(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "geist.woff2" => include_bytes!("../../../../assets/desktop/fonts/geist.woff2"),
        "geist-mono.woff2" => include_bytes!("../../../../assets/desktop/fonts/geist-mono.woff2"),
        "niphra-serif.woff2" => include_bytes!("../../../../assets/desktop/fonts/niphra-serif.woff2"),
        "atkinson.woff2" => include_bytes!("../../../../assets/desktop/fonts/atkinson.woff2"),
        "atkinson-mono.woff2" => include_bytes!("../../../../assets/desktop/fonts/atkinson-mono.woff2"),
        "spline-sans.woff2" => include_bytes!("../../../../assets/desktop/fonts/spline-sans.woff2"),
        "spline-sans-mono.woff2" => include_bytes!("../../../../assets/desktop/fonts/spline-sans-mono.woff2"),
        "chivo.woff2" => include_bytes!("../../../../assets/desktop/fonts/chivo.woff2"),
        "chivo-mono.woff2" => include_bytes!("../../../../assets/desktop/fonts/chivo-mono.woff2"),
        "red-hat.woff2" => include_bytes!("../../../../assets/desktop/fonts/red-hat.woff2"),
        "red-hat-mono.woff2" => include_bytes!("../../../../assets/desktop/fonts/red-hat-mono.woff2"),
        _ => return None,
    })
}

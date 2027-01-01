//! Icons: the exact SVG paths of `assets/desktop/index.html`, served to GPUI
//! through an [`AssetSource`]. GPUI paints an SVG as a mask in the element's
//! text color, so stroke-only icons are given a solid stroke here.

use gpui_kit::{AssetSource, Result, SharedString};
use std::borrow::Cow;

const STROKE: &str = r##"fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round""##;

fn stroke(d: &str, width: f32) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="{d}" {}/></svg>"##,
        STROKE.replace("1.6", &width.to_string())
    )
}

/// The Helix mark (three strokes).
pub const LOGO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="8 8 48 48"><path d="M17 10 27 15.8V25.9L17 31.7Z"/><path d="M17 54V35.2L37 23.6V15.8L47 10V28.8L27 40.4V48.2Z"/><path d="M47 54 37 48.2V38.1L47 32.3Z"/></svg>"##;

/// One stroke of the working mark, so each can pulse on its own.
fn mark_part(i: usize) -> String {
    let d = ["M17 10 27 15.8V25.9L17 31.7Z", "M17 54V35.2L37 23.6V15.8L47 10V28.8L27 40.4V48.2Z", "M47 54 37 48.2V38.1L47 32.3Z"][i];
    format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="14 8 36 48"><path d="{d}"/></svg>"##)
}

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let svg = match path {
            "hx/logo.svg" => LOGO.to_string(),
            "hx/mark-0.svg" => mark_part(0),
            "hx/mark-1.svg" => mark_part(1),
            "hx/mark-2.svg" => mark_part(2),
            "hx/helix.svg" => include_str!("../../../assets/desktop/helix.svg").to_string(),
            "hx/plus.svg" => stroke("M10 4.5v11M4.5 10h11", 2.0),
            "hx/send.svg" => stroke("M10 16V4.5M5 9.5l5-5 5 5", 2.0),
            "hx/stop.svg" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><rect x="6" y="6" width="8" height="8" rx="1"/></svg>"##.to_string(),
            "hx/menu.svg" => stroke("M3 5.5h14M3 10h14M3 14.5h14", 1.6),
            "hx/dots.svg" => stroke("M4 10h.01M10 10h.01M16 10h.01", 2.6),
            "hx/image.svg" => stroke("M3 4h14v12H3zM3 13.5l4-4 3.5 3.5 2.5-2.5 4 4M12.7 7.3h.01", 1.6),
            "hx/chevron.svg" => stroke("M6 8l4 4 4-4", 1.8),
            "hx/tick.svg" => stroke("M4.5 10.5l3.5 3.5 7.5-8", 2.2),
            "hx/trash.svg" => stroke("M4 6h12M8 6V4h4v2M5.5 6l.7 10h7.6l.7-10M8.5 9v4.5M11.5 9v4.5", 1.6),
            "hx/bulb.svg" => stroke("M7.5 14.5h5M8.5 17h3M10 3a5 5 0 0 0-3 9c.6.5 1 1.2 1 2h4c0-.8.4-1.5 1-2a5 5 0 0 0-3-9z", 1.6),
            "hx/theme.svg" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><circle cx="10" cy="10" r="6.5" fill="none" stroke="#000" stroke-width="1.6"/><path d="M10 3.5a6.5 6.5 0 0 1 0 13z"/></svg>"##.to_string(),
            // Icons the styled components draw (inputs, scrollbars...).
            other => return gpui_kit::assets::Assets.load(other),
        };
        Ok(Some(Cow::Owned(svg.into_bytes())))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

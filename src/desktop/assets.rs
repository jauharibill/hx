//! The web UI, compiled into the binary: no build step, nothing fetched.

pub const INDEX_HTML: &str = include_str!("../../assets/desktop/index.html");
pub const APP_CSS: &str = include_str!("../../assets/desktop/app.css");
pub const APP_JS: &str = include_str!("../../assets/desktop/app.js");

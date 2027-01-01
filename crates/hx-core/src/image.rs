use crate::model::Part;
use anyhow::{anyhow, bail, Result};
use base64::Engine as _;
use std::path::{Path, PathBuf};

/// Maximum image size accepted (bytes) unless overridden by `[limits] image_max_bytes`.
pub const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;

/// Supported image formats, detected from magic bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Gif,
    WebP,
}

impl ImageKind {
    pub fn media_type(self) -> &'static str {
        match self {
            ImageKind::Png => "image/png",
            ImageKind::Jpeg => "image/jpeg",
            ImageKind::Gif => "image/gif",
            ImageKind::WebP => "image/webp",
        }
    }

    #[allow(dead_code)]
    pub fn ext(self) -> &'static str {
        match self {
            ImageKind::Png => "png",
            ImageKind::Jpeg => "jpg",
            ImageKind::Gif => "gif",
            ImageKind::WebP => "webp",
        }
    }
}

/// Detect an image format from its leading bytes.
pub fn detect(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageKind::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageKind::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageKind::Gif);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageKind::WebP);
    }
    None
}

/// True when the extension looks like an image file (used to auto-attach paths).
pub fn is_image_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp")
    )
}

/// Read an image file into a `Part::Image`, enforcing size and safety limits.
///
/// Refuses credential/secret paths (same guardrail as `read_file`), non-images,
/// and files larger than `max_bytes`.
pub fn load(path: &Path, max_bytes: usize) -> Result<Part> {
    if let Some(target) = crate::guard::credential_path(path) {
        bail!("guardrail: `{target}` looks like a credential/secret file, refusing to attach it as an image");
    }
    let meta = std::fs::metadata(path).map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let max_bytes = if max_bytes == 0 { DEFAULT_MAX_BYTES } else { max_bytes };
    if meta.len() as usize > max_bytes {
        bail!(
            "{} is {} bytes, over the {} byte image limit (raise [limits] image_max_bytes or shrink the image)",
            path.display(),
            meta.len(),
            max_bytes
        );
    }
    let bytes = std::fs::read(path).map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    let kind = detect(&bytes).ok_or_else(|| {
        anyhow!("{} is not a supported image (png, jpeg, gif, webp)", path.display())
    })?;
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Part::Image { media_type: kind.media_type().to_string(), data })
}

/// Build an image part from raw bytes (used by channels that download a file).
///
/// The format is detected from the magic bytes and the size is checked against
/// `max_bytes`, so a huge or non-image payload is rejected before it reaches
/// the provider.
pub fn from_bytes(bytes: &[u8], max_bytes: usize) -> Result<Part> {
    let max_bytes = if max_bytes == 0 { DEFAULT_MAX_BYTES } else { max_bytes };
    if bytes.is_empty() {
        bail!("the image is empty");
    }
    if bytes.len() > max_bytes {
        bail!(
            "image is {} bytes, over the {} byte limit",
            bytes.len(),
            max_bytes
        );
    }
    let kind = detect(bytes).ok_or_else(|| anyhow!("not a supported image (png, jpeg, gif, webp)"))?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(Part::Image { media_type: kind.media_type().to_string(), data })
}

/// Build a `data:` URL for providers that expect inline image URLs (OpenAI style).
pub fn data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

/// Outcome of inspecting a plain chat input line for an image path reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathHint {
    /// The whole input (or a single quoted token) points at an existing image file.
    Single(PathBuf),
    /// No image path found.
    None,
}

/// If the input is exactly one existing image path (optionally quoted), return it.
/// Used by `hx chat` / `hx run` so pasting a path just works.
pub fn single_path_hint(input: &str, workdir: &Path) -> PathHint {
    let trimmed = input.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() || trimmed.contains('\n') {
        return PathHint::None;
    }
    let candidate = crate::guard::resolve_path(workdir, trimmed);
    if is_image_path(&candidate) && candidate.is_file() {
        return PathHint::Single(candidate);
    }
    PathHint::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats_from_magic_bytes() {
        assert_eq!(detect(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]), Some(ImageKind::Png));
        assert_eq!(detect(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(ImageKind::Jpeg));
        assert_eq!(detect(b"GIF89a..."), Some(ImageKind::Gif));
        assert_eq!(detect(b"RIFF\x00\x00\x00\x00WEBPVP8"), Some(ImageKind::WebP));
        assert_eq!(detect(b"not an image"), None);
        assert_eq!(detect(b""), None);
    }

    #[test]
    fn media_types_and_extensions() {
        assert_eq!(ImageKind::Png.media_type(), "image/png");
        assert_eq!(ImageKind::Jpeg.media_type(), "image/jpeg");
        assert_eq!(ImageKind::Gif.ext(), "gif");
    }

    #[test]
    fn load_encodes_base64_and_rejects_non_images() {
        let dir = std::env::temp_dir().join(format!("hx-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3]).unwrap();
        let part = load(&png, DEFAULT_MAX_BYTES).unwrap();
        match part {
            Part::Image { media_type, data } => {
                assert_eq!(media_type, "image/png");
                assert!(!data.starts_with("data:"));
                let raw = base64::engine::general_purpose::STANDARD.decode(&data).unwrap();
                assert_eq!(&raw[..4], &[0x89, b'P', b'N', b'G']);
            }
            _ => panic!("expected image part"),
        }
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"hello").unwrap();
        assert!(load(&txt, DEFAULT_MAX_BYTES).is_err());

        let big = dir.join("big.png");
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend(std::iter::repeat(0u8).take(2048));
        std::fs::write(&big, &bytes).unwrap();
        let err = load(&big, 1024).unwrap_err().to_string();
        assert!(err.contains("image limit"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_refuses_credential_paths() {
        let home = std::env::temp_dir().join(format!("hx-img-cred-{}", uuid::Uuid::new_v4()));
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let key = ssh.join("id_rsa.png");
        std::fs::write(&key, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).unwrap();
        // Absolute paths inside ~/.ssh are credential-guarded regardless of extension.
        let err = load(&key, DEFAULT_MAX_BYTES).unwrap_err().to_string();
        assert!(err.contains("guardrail"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn from_bytes_encodes_and_validates() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 9];
        let part = from_bytes(&png, DEFAULT_MAX_BYTES).unwrap();
        match part {
            Part::Image { media_type, data } => {
                assert_eq!(media_type, "image/png");
                let raw = base64::engine::general_purpose::STANDARD.decode(&data).unwrap();
                assert_eq!(raw, png);
            }
            _ => panic!("expected an image part"),
        }
        assert!(from_bytes(b"not an image", DEFAULT_MAX_BYTES).is_err());
        assert!(from_bytes(&[], DEFAULT_MAX_BYTES).is_err());
        assert!(from_bytes(&png, 4).is_err(), "size limit is enforced");
    }

    #[test]
    fn single_path_hint_finds_relative_image() {
        let dir = std::env::temp_dir().join(format!("hx-img-hint-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("err.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]).unwrap();
        let expected = png.canonicalize().unwrap();
        assert_eq!(single_path_hint("\"err.png\"", &dir), PathHint::Single(expected));
        assert_eq!(single_path_hint("explain err.png please", &dir), PathHint::None);
        assert_eq!(single_path_hint("missing.png", &dir), PathHint::None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_image_path_checks_extension() {
        assert!(is_image_path(Path::new("a/b/Shot.PNG")));
        assert!(is_image_path(Path::new("x.jpeg")));
        assert!(!is_image_path(Path::new("x.txt")));
        assert!(!is_image_path(Path::new("png")));
    }
}

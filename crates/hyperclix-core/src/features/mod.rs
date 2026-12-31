//! Core vertical feature engines built directly on `Session` and emitting into `CoreEvent`.
pub mod apps;
pub mod calling;
pub mod camera;
pub mod clipboard;
pub mod desktop;
pub(crate) mod hardware;
pub mod mishare;
pub mod phone;
pub mod relay;

use std::path::Path;

/// Sanitize a peer-supplied filename into a safe single-segment basename.
pub(crate) fn safe_filename(raw: &str, fallback: &str) -> String {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = tail.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim().trim_start_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Lightweight extension-based MIME classifier (zero external MIME database crate).
pub fn guess_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/x-wav",
        Some("ogg") => "audio/ogg",
        Some("flac") => "audio/x-flac",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("rar") => "application/rar",
        Some("tar") => "application/x-tar",
        Some("apk") => "application/vnd.android.package-archive",
        Some("txt" | "md" | "log") => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("xml") => "text/xml",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_untrusted_filenames() {
        assert_eq!(safe_filename("../../.bashrc", "file"), "bashrc");
        assert_eq!(safe_filename(r"C:\dir\report.pdf", "file"), "report.pdf");
        assert_eq!(safe_filename("a\0b\nc\r\td.txt", "file"), "abcd.txt");
        assert_eq!(safe_filename("... ", "file"), "file");
        assert_eq!(safe_filename("dir/", "file"), "file");
        assert_eq!(safe_filename("  photo 01.png  ", "file"), "photo 01.png");
    }
}

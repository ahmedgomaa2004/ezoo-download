//! Working out a good, safe file name for a download.

use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};

/// Extension used while a file is still downloading.
pub const PART_EXT: &str = "sgpart";

/// Maximum UTF-8 byte length kept for a sanitized file name.
/// Leaves ample headroom under POSIX/Android `NAME_MAX` (255 bytes) for
/// `unique_name` suffixes (` (9999)`), temp prefixes (`{id}-` / `.`), and
/// temp suffixes (`.audio.sgparts`, `.video.sgpart`, `.sgpart`), while also
/// staying well within Windows 255 UTF-16 code unit limits.
pub const MAX_NAME_BYTES: usize = 180;

/// Maximum UTF-8 byte length treated as a file extension when truncating.
/// Prevents a dot inside a long title without a real extension from forcing
/// the stem to collapse to 1 character while keeping an oversized "extension".
const MAX_EXT_BYTES: usize = 24;

/// Read the file name out of a `Content-Disposition` header.
/// Handles both `filename="a.zip"` and RFC 5987 `filename*=UTF-8''a%20b.zip`.
pub fn from_content_disposition(value: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    let mut extended: Option<String> = None;
    for part in value.split(';') {
        let part = part.trim();
        let Some((key, val)) = part.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim().trim_matches('"');
        if key == "filename*" {
            // charset'lang'encoded-value
            let encoded = val.splitn(3, '\'').nth(2).unwrap_or(val);
            extended = Some(percent_decode_str(encoded).decode_utf8_lossy().into_owned());
        } else if key == "filename" {
            let decoded = if val.contains('%') {
                percent_decode_str(val).decode_utf8_lossy().into_owned()
            } else {
                val.to_string()
            };
            plain = Some(decoded);
        }
    }
    extended.or(plain).filter(|s| !s.trim().is_empty())
}

/// Last path segment of a URL, percent-decoded.
pub fn from_url(u: &str) -> Option<String> {
    let parsed = url::Url::parse(u).ok()?;
    let last = parsed
        .path_segments()?
        .rfind(|s| !s.is_empty())?
        .to_string();
    let name = percent_decode_str(&last).decode_utf8_lossy().into_owned();
    if name.trim().is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Make a name valid on Windows (the strictest file system we target).
pub fn sanitize(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    // no trailing dots or spaces on Windows
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        return "download".into();
    }
    let stem_upper = out
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let out = if RESERVED.contains(&stem_upper.as_str()) {
        format!("_{out}")
    } else {
        out
    };
    truncate_keep_ext(&out, MAX_NAME_BYTES)
}

/// Return the longest valid UTF-8 prefix of `s` whose byte length is at most `max_bytes`.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_preservable_ext(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= MAX_EXT_BYTES && !ext.chars().any(char::is_whitespace)
}

fn truncate_keep_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    if is_preservable_ext(ext) && ext.len() + 2 <= max_bytes {
        let budget = max_bytes - ext.len() - 1;
        let kept = truncate_utf8(stem, budget).trim_end_matches(['.', ' ']);
        let kept = if kept.is_empty() { "_" } else { kept };
        format!("{kept}.{ext}")
    } else {
        let kept = truncate_utf8(name, max_bytes).trim_end_matches(['.', ' ']);
        if kept.is_empty() {
            "download".into()
        } else {
            kept.to_string()
        }
    }
}

/// ("archive.tar", "gz") for "archive.tar.gz"; ("name", "") without extension.
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

pub fn extension(name: &str) -> String {
    split_ext(name).1.to_ascii_lowercase()
}

/// Add an extension guessed from the MIME type when the name has none.
pub fn ensure_extension(name: String, content_type: Option<&str>) -> String {
    if !split_ext(&name).1.is_empty() {
        return name;
    }
    let mime = content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/mp2t" => "ts",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-rar-compressed" | "application/vnd.rar" => "rar",
        "application/x-7z-compressed" => "7z",
        "application/x-msdownload"
        | "application/vnd.microsoft.portable-executable"
        | "application/x-dosexec"
        | "application/x-msdos-program" => "exe",
        "application/x-msi" => "msi",
        "application/vnd.android.package-archive" => "apk",
        "application/x-iso9660-image" => "iso",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "text/plain" => "txt",
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" => "ts",
        _ => "",
    };
    if ext.is_empty() {
        name
    } else {
        let budget = MAX_NAME_BYTES.saturating_sub(ext.len() + 1);
        let stem = if name.len() > budget {
            let t = truncate_utf8(&name, budget).trim_end_matches(['.', ' ']);
            if t.is_empty() { "download" } else { t }
        } else {
            &name
        };
        format!("{stem}.{ext}")
    }
}

/// Pick a path in `dir` that is not taken yet by a finished file or a
/// partial download: "file.zip", "file (1).zip", "file (2).zip", ...
pub fn unique_name(dir: &Path, name: &str) -> String {
    let taken = |n: &str| {
        dir.join(n).exists() || dir.join(format!("{n}.{PART_EXT}")).exists()
    };
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    let keep_ext = is_preservable_ext(ext);
    for i in 1..10_000 {
        let suffix = format!(" ({i})");
        let candidate = if keep_ext {
            let budget = MAX_NAME_BYTES.saturating_sub(suffix.len() + ext.len() + 1);
            let kept = if stem.len() > budget {
                let t = truncate_utf8(stem, budget).trim_end_matches(['.', ' ']);
                if t.is_empty() { "_" } else { t }
            } else {
                stem
            };
            format!("{kept}{suffix}.{ext}")
        } else {
            let budget = MAX_NAME_BYTES.saturating_sub(suffix.len());
            let kept = if name.len() > budget {
                let t = truncate_utf8(name, budget).trim_end_matches(['.', ' ']);
                if t.is_empty() { "download" } else { t }
            } else {
                name
            };
            format!("{kept}{suffix}")
        };
        if !taken(&candidate) {
            return candidate;
        }
    }
    name.to_string()
}

pub fn part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.{PART_EXT}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_variants() {
        assert_eq!(
            from_content_disposition("attachment; filename=\"report.pdf\"").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            from_content_disposition("attachment; filename=a.zip; filename*=UTF-8''%D9%85%D9%84%D9%81.zip")
                .as_deref(),
            Some("ملف.zip")
        );
        assert_eq!(from_content_disposition("inline"), None);
    }

    #[test]
    fn url_names() {
        assert_eq!(
            from_url("https://example.com/files/My%20File.pdf?token=1").as_deref(),
            Some("My File.pdf")
        );
        assert_eq!(from_url("https://x.com/"), None);
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("a:b*c?.zip"), "a_b_c_.zip");
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("name. . "), "name");
        assert_eq!(sanitize(""), "download");
    }

    #[test]
    fn extensions() {
        assert_eq!(split_ext("a.tar.gz"), ("a.tar", "gz"));
        assert_eq!(split_ext(".hidden"), (".hidden", ""));
        assert_eq!(ensure_extension("video".into(), Some("video/mp4; x=y")), "video.mp4");
        assert_eq!(ensure_extension("a.bin".into(), Some("video/mp4")), "a.bin");
        assert_eq!(ensure_extension("setup.exe".into(), Some("application/octet-stream")), "setup.exe");
        assert_eq!(ensure_extension("installer".into(), Some("application/x-msdownload")), "installer.exe");
        assert_eq!(ensure_extension("installer".into(), Some("application/x-dosexec")), "installer.exe");
        assert_eq!(ensure_extension("raw".into(), Some("application/octet-stream")), "raw");
    }

    #[test]
    fn multibyte_utf8_names_stay_within_name_max_issue_96() {
        // 200 Arabic chars = 400 UTF-8 bytes; previously kept 180 chars (360 bytes),
        // which fails on Android/Linux (NAME_MAX = 255 bytes) with ENAMETOOLONG.
        let arabic = format!("{}.mp4", "م".repeat(200));
        let clean = sanitize(&arabic);
        assert!(clean.len() <= MAX_NAME_BYTES, "got {} bytes", clean.len());
        assert!(clean.ends_with(".mp4"));
        assert!(clean.len() + ".audio.sgparts".len() + 12 <= 255);

        // 4-byte emoji characters must truncate on char boundaries.
        let emoji = format!("{}.exe", "🔥".repeat(100));
        let clean_emoji = sanitize(&emoji);
        assert!(clean_emoji.len() <= MAX_NAME_BYTES);
        assert!(clean_emoji.ends_with(".exe"));

        // Long title containing a period followed by words (not a real extension).
        let sentence = format!("مقدمة. {}", "شرح طويل جدا ".repeat(30));
        let clean_sentence = sanitize(&sentence);
        assert!(clean_sentence.len() <= MAX_NAME_BYTES);

        // Oversized bogus extension after a dot must also be capped.
        let bogus_ext = format!("a.{}", "x".repeat(300));
        let clean_bogus = sanitize(&bogus_ext);
        assert!(clean_bogus.len() <= MAX_NAME_BYTES);

        // ensure_extension on an already maxed-out Arabic stem must still respect MAX_NAME_BYTES.
        let maxed = sanitize(&"ا".repeat(200));
        assert_eq!(maxed.len(), MAX_NAME_BYTES);
        let with_ext = ensure_extension(maxed, Some("video/mp4"));
        assert!(with_ext.len() <= MAX_NAME_BYTES);
        assert!(with_ext.ends_with(".mp4"));

        // unique_name on a colliding maxed-out Arabic filename must also stay within MAX_NAME_BYTES.
        let dir = std::env::temp_dir().join(format!("ezoo-fname-96-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&clean), b"x").unwrap();
        let next = unique_name(&dir, &clean);
        assert_ne!(next, clean);
        assert!(next.len() <= MAX_NAME_BYTES, "got {} bytes", next.len());
        assert!(next.ends_with(" (1).mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

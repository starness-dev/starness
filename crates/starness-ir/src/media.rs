//! Canonical media classification and library-backed MIME detection.

use serde::{Deserialize, Serialize};

const OCTET_STREAM: &str = "application/octet-stream";

/// Coarse representation class for HTTP and tool response bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Empty,
    Json,
    Text,
    Binary,
}

impl MediaKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Json => "json",
            Self::Text => "text",
            Self::Binary => "binary",
        }
    }
}

/// Classifies an optional HTTP `Content-Type` header value into a [`MediaKind`].
///
/// Parses the header with [`mime::Mime`] and returns `None` when missing, empty,
/// or malformed so callers can fall back cleanly.
pub fn classify_content_type(content_type: Option<&str>) -> Option<MediaKind> {
    let parsed: mime::Mime = content_type?.trim().parse().ok()?;
    if parsed.type_().as_str().is_empty() || parsed.subtype().as_str().is_empty() {
        return None;
    }

    if (parsed.type_() == mime::APPLICATION && parsed.subtype() == mime::JSON)
        || (parsed.type_() == mime::TEXT && parsed.subtype() == mime::JSON)
        || parsed.suffix() == Some(mime::JSON)
    {
        return Some(MediaKind::Json);
    }

    if parsed.type_() == mime::TEXT
        || parsed.suffix() == Some(mime::XML)
        || (parsed.type_() == mime::APPLICATION
            && matches!(
                parsed.subtype().as_str(),
                "xml"
                    | "javascript"
                    | "ecmascript"
                    | "x-www-form-urlencoded"
                    | "yaml"
                    | "x-yaml"
                    | "toml"
                    | "csv"
                    | "sql"
                    | "graphql"
                    | "ndjson"
                    | "x-ndjson"
            ))
    {
        return Some(MediaKind::Text);
    }

    Some(MediaKind::Binary)
}

/// Infers a canonical MIME type from a filename's extension via [`mime_guess`].
///
/// Splits on both `/` and `\` so Windows-style paths behave identically on Unix
/// and dotted directory names without a file extension return
/// `"application/octet-stream"`.
pub fn infer_mime_from_filename(filename: &str) -> &'static str {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    mime_guess::from_path(base)
        .first_raw()
        .unwrap_or(OCTET_STREAM)
}

fn parse_specific_mime(raw: Option<&str>) -> Option<String> {
    let parsed: mime::Mime = raw?.trim().parse().ok()?;
    if parsed.type_().as_str().is_empty() || parsed.subtype().as_str().is_empty() {
        return None;
    }
    let essence = parsed.essence_str().to_ascii_lowercase();
    if essence.is_empty() || essence == OCTET_STREAM {
        None
    } else {
        Some(essence)
    }
}

fn is_specific_zip_container(mime_type: &str) -> bool {
    mime_type.starts_with("application/vnd.openxmlformats-officedocument.")
        || mime_type.starts_with("application/vnd.oasis.opendocument.")
        || matches!(
            mime_type,
            "application/epub+zip"
                | "application/java-archive"
                | "application/vnd.android.package-archive"
        )
        || mime_type.ends_with("+zip")
}

fn is_specific_xml_markup(mime_type: &str) -> bool {
    mime_type.ends_with("+xml") || mime_type == "image/svg+xml" || mime_type == "application/xhtml+xml"
}

fn is_text_like(mime_type: &str) -> bool {
    matches!(
        classify_content_type(Some(mime_type)),
        Some(MediaKind::Text | MediaKind::Json)
    )
}

/// Detects the canonical MIME type for a payload using magic-byte sniffing ([`infer`]),
/// binary/text inspection ([`content_inspector`]), declared `Content-Type` ([`mime`]),
/// and filename extension ([`mime_guess`]).
///
/// Magic-byte signatures override missing, generic, or spoofed/mismatched headers and
/// extensions, while preserving more specific ZIP-based container and XML/HTML/SVG types.
pub fn detect_mime(
    filename: Option<&str>,
    declared_content_type: Option<&str>,
    bytes: &[u8],
) -> String {
    let declared = parse_specific_mime(declared_content_type);
    let ext_mime = filename
        .map(infer_mime_from_filename)
        .filter(|m| *m != OCTET_STREAM);

    if let Some(kind) = infer::get(bytes) {
        let sniffed = kind.mime_type();
        if sniffed == "application/zip"
            && let Some(specific) = declared
                .as_deref()
                .filter(|m| is_specific_zip_container(m))
                .or_else(|| ext_mime.filter(|m| is_specific_zip_container(m)))
        {
            return specific.to_owned();
        }
        if matches!(sniffed, "text/xml" | "application/xml")
            && let Some(specific) = declared
                .as_deref()
                .filter(|m| is_specific_xml_markup(m))
                .or_else(|| ext_mime.filter(|m| is_specific_xml_markup(m)))
        {
            return specific.to_owned();
        }
        return sniffed.to_owned();
    }

    let inspected = if bytes.is_empty() {
        None
    } else {
        Some(content_inspector::inspect(bytes))
    };
    let is_binary = inspected.is_some_and(|ct| {
        ct.is_binary()
            || (matches!(
                ct,
                content_inspector::ContentType::UTF_8 | content_inspector::ContentType::UTF_8_BOM
            ) && std::str::from_utf8(bytes).is_err())
    });

    if let Some(decl) = declared {
        if is_binary && is_text_like(&decl) {
            return OCTET_STREAM.to_owned();
        }
        return decl;
    }

    if let Some(ext) = ext_mime {
        if is_binary && is_text_like(ext) {
            return OCTET_STREAM.to_owned();
        }
        if !is_binary && !bytes.is_empty() && !is_text_like(ext) {
            return "text/plain".to_owned();
        }
        return ext.to_owned();
    }

    if !is_binary && inspected.is_some_and(content_inspector::ContentType::is_text) {
        "text/plain".to_owned()
    } else {
        OCTET_STREAM.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_content_type_handles_json_text_binary_missing_and_malformed() {
        // XML/HTML cross-reclassification guards.
        assert_eq!(
            detect_mime(Some("x.html"), None, b"<?xml version=\"1.0\"?><doc/>"),
            "text/xml"
        );
        assert_eq!(
            detect_mime(None, Some("image/svg+xml"), b"<!DOCTYPE html><html><body>hi</body></html>"),
            "text/html"
        );
        // Plain text with binary extension must not be promoted to image/png.
        assert_eq!(
            detect_mime(Some("notes.png"), None, b"plain text payload"),
            "text/plain"
        );
        // Invalid UTF-8 bytes without early NUL or BOM must classify as octet-stream.
        assert_eq!(
            detect_mime(None, None, &[0x80, 0x81, 0x82, b'a']),
            "application/octet-stream"
        );
        assert_eq!(classify_content_type(None), None);
        assert_eq!(classify_content_type(Some("")), None);
        assert_eq!(classify_content_type(Some("   ; charset=utf-8")), None);
        assert_eq!(classify_content_type(Some("not-a-mime")), None);
        assert_eq!(classify_content_type(Some("; charset=utf-8")), None);
        assert_eq!(classify_content_type(Some("text/")), None);
        assert_eq!(classify_content_type(Some("/plain")), None);

        for ct in [
            "application/json",
            "Application/Problem+JSON; charset=utf-8; version=1",
            "text/json",
            "application/vnd.api+json",
            "application/ld+json",
        ] {
            assert_eq!(
                classify_content_type(Some(ct)),
                Some(MediaKind::Json),
                "ct={ct}"
            );
        }

        for ct in [
            "text/plain; charset=utf-8",
            "text/html",
            "image/svg+xml",
            "application/atom+xml",
            "application/xml",
            "application/x-www-form-urlencoded",
            "application/javascript",
            "application/ecmascript",
            "application/yaml",
            "application/x-yaml",
            "application/toml",
            "application/csv",
            "application/sql",
            "application/graphql",
            "application/ndjson",
            "application/x-ndjson",
        ] {
            assert_eq!(
                classify_content_type(Some(ct)),
                Some(MediaKind::Text),
                "ct={ct}"
            );
        }

        for ct in [
            "application/octet-stream",
            "image/png",
            "application/pdf",
            "application/wasm",
        ] {
            assert_eq!(
                classify_content_type(Some(ct)),
                Some(MediaKind::Binary),
                "ct={ct}"
            );
        }
    }

    #[test]
    fn infer_mime_from_filename_covers_broad_iana_extensions_and_paths() {
        let cases = [
            ("photo.PNG", "image/png"),
            ("pic.jpg", "image/jpeg"),
            ("pic.jpeg", "image/jpeg"),
            ("anim.gif", "image/gif"),
            ("hero.webp", "image/webp"),
            ("modern.avif", "image/avif"),
            ("icon.svg", "image/svg+xml"),
            ("a/b.dir/report.pdf", "application/pdf"),
            ("notes.txt", "text/plain"),
            ("notes.md", "text/markdown"),
            ("notes.markdown", "text/markdown"),
            ("data.json", "application/json"),
            ("table.csv", "text/csv"),
            ("index.html", "text/html"),
            ("feed.xml", "text/xml"),
            ("song.mp3", "audio/mpeg"),
            ("clip.wav", "audio/wav"),
            ("video.mp4", "video/mp4"),
            ("archive.zip", "application/zip"),
            ("mod.wasm", "application/wasm"),
            ("cfg.yaml", "text/x-yaml"),
            ("app.ts", "video/vnd.dlna.mpeg-tts"),
            ("lib.rs", "text/x-rust"),
            (
                "doc.docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (
                "sheet.xlsx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            (r"C:\foo\bar\pic.PNG", "image/png"),
            (".env", "application/octet-stream"),
            (".gitignore", "application/octet-stream"),
            ("dir.with.dot/readme", "application/octet-stream"),
            ("unknown.starness_ext", "application/octet-stream"),
        ];
        for (name, expected) in cases {
            let actual = infer_mime_from_filename(name);
            assert_eq!(actual, expected, "filename={name}");
        }
    }

    #[test]
    fn detect_mime_corrects_spoofed_and_missing_headers_via_magic_bytes() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        assert_eq!(detect_mime(Some("evil.txt"), Some("image/jpeg"), png), "image/png");
        assert_eq!(detect_mime(Some("evil.txt"), Some("text/plain"), png), "image/png");
        assert_eq!(detect_mime(Some("photo.jpg"), None, png), "image/png");
        assert_eq!(detect_mime(None, Some(";;;invalid"), png), "image/png");

        let jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01";
        assert_eq!(detect_mime(Some("doc.pdf"), None, jpeg), "image/jpeg");

        let pdf = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n";
        assert_eq!(
            detect_mime(None, Some("application/octet-stream"), pdf),
            "application/pdf"
        );

        let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";
        assert_eq!(detect_mime(None, None, gif), "image/gif");

        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        assert_eq!(detect_mime(None, None, webp), "image/webp");

        let gzip = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03";
        assert_eq!(detect_mime(Some("blob.txt"), None, gzip), "application/gzip");

        let wasm = b"\x00asm\x01\x00\x00\x00";
        assert_eq!(detect_mime(Some("fake.txt"), None, wasm), "application/wasm");
    }

    #[test]
    fn detect_mime_preserves_zip_and_xml_container_specific_types() {
        // Minimal ZIP local file header magic bytes.
        let zip = b"PK\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        assert_eq!(detect_mime(None, None, zip), "application/zip");
        assert_eq!(detect_mime(Some("archive.zip"), None, zip), "application/zip");
        let docx_mime =
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        assert_eq!(
            detect_mime(Some("report.docx"), Some("application/octet-stream"), zip),
            docx_mime
        );
        assert_eq!(
            detect_mime(Some("upload.bin"), Some(docx_mime), zip),
            docx_mime
        );
        let xlsx_mime = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
        assert_eq!(detect_mime(Some("sheet.xlsx"), None, zip), xlsx_mime);
        assert_eq!(
            detect_mime(Some("book.epub"), None, zip),
            "application/epub+zip"
        );
        assert_eq!(
            detect_mime(Some("app.jar"), None, zip),
            "application/java-archive"
        );

        let svg_xml = br#"<?xml version="1.0" encoding="UTF-8"?><svg xmlns="http://www.w3.org/2000/svg"></svg>"#;
        assert_eq!(
            detect_mime(Some("icon.svg"), Some("image/svg+xml"), svg_xml),
            "image/svg+xml"
        );
        assert_eq!(
            detect_mime(Some("feed.rss"), Some("application/rss+xml"), svg_xml),
            "application/rss+xml"
        );
        assert_eq!(
            detect_mime(Some("icon.svg"), Some("text/plain"), svg_xml),
            "image/svg+xml"
        );
    }

    #[test]
    fn detect_mime_handles_binary_disguised_as_text_utf_text_empty_and_malformed_headers() {
        let nul_binary = b"hello\x00\x01\x02\x03world\xff\xfe";
        assert_eq!(
            detect_mime(None, Some("text/plain"), nul_binary),
            "application/octet-stream"
        );
        assert_eq!(
            detect_mime(Some("fake.txt"), None, nul_binary),
            "application/octet-stream"
        );

        assert_eq!(detect_mime(None, None, b"hello world\n"), "text/plain");
        assert_eq!(
            detect_mime(None, Some("application/octet-stream"), b"hello world\n"),
            "text/plain"
        );

        // UTF-16LE BOM text must stay text/plain rather than binary.
        let utf16_le = b"\xff\xfeh\x00e\x00l\x00l\x00o\x00\n\x00";
        assert_eq!(detect_mime(None, None, utf16_le), "text/plain");

        // Empty payloads fall back to octet-stream unless a valid extension or header is present.
        assert_eq!(detect_mime(None, None, b""), "application/octet-stream");
        assert_eq!(detect_mime(Some("notes.md"), None, b""), "text/markdown");
        assert_eq!(
            detect_mime(None, Some("application/json; charset=utf-8"), b""),
            "application/json"
        );

        // Malformed header falls back to extension, then content_inspector.
        assert_eq!(
            detect_mime(Some("readme.md"), Some(";;;invalid"), b"hi"),
            "text/markdown"
        );
        assert_eq!(
            detect_mime(None, Some(";;;invalid"), b"plain text"),
            "text/plain"
        );
    }
}

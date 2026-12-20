//! Canonical media classification, MIME inference, and blob reference ontology.

use serde::{Deserialize, Serialize};

/// Durable reference to an uploaded or stored binary/text blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub blob_id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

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
/// Returns `None` when the header is missing or empty so callers can apply a
/// backwards-compatible sniffing fallback.
pub fn classify_content_type(content_type: Option<&str>) -> Option<MediaKind> {
    let media_type = content_type?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type.is_empty() {
        return None;
    }

    if media_type == "application/json"
        || media_type == "text/json"
        || media_type.ends_with("+json")
    {
        return Some(MediaKind::Json);
    }

    if media_type.starts_with("text/")
        || media_type == "application/xml"
        || media_type.ends_with("+xml")
        || matches!(
            media_type.as_str(),
            "application/javascript"
                | "application/ecmascript"
                | "application/x-www-form-urlencoded"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/csv"
                | "application/sql"
                | "application/graphql"
        )
    {
        return Some(MediaKind::Text);
    }

    Some(MediaKind::Binary)
}

/// Infers a canonical MIME type from a filename's extension.
pub fn infer_mime_from_filename(filename: &str) -> &'static str {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let ext = base
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("txt" | "log") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("xml") => "application/xml",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_content_type_handles_json_text_binary_and_missing() {
        assert_eq!(classify_content_type(None), None);
        assert_eq!(classify_content_type(Some("")), None);
        assert_eq!(classify_content_type(Some("   ; charset=utf-8")), None);

        assert_eq!(
            classify_content_type(Some("application/json")),
            Some(MediaKind::Json)
        );
        assert_eq!(
            classify_content_type(Some("Application/JSON; charset=utf-8")),
            Some(MediaKind::Json)
        );
        assert_eq!(
            classify_content_type(Some("application/problem+json")),
            Some(MediaKind::Json)
        );
        assert_eq!(
            classify_content_type(Some("text/json")),
            Some(MediaKind::Json)
        );

        assert_eq!(
            classify_content_type(Some("text/plain; charset=utf-8")),
            Some(MediaKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("text/html")),
            Some(MediaKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("image/svg+xml")),
            Some(MediaKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("application/xml")),
            Some(MediaKind::Text)
        );
        assert_eq!(
            classify_content_type(Some("application/x-www-form-urlencoded")),
            Some(MediaKind::Text)
        );

        assert_eq!(
            classify_content_type(Some("application/octet-stream")),
            Some(MediaKind::Binary)
        );
        assert_eq!(
            classify_content_type(Some("image/png")),
            Some(MediaKind::Binary)
        );
        assert_eq!(
            classify_content_type(Some("application/pdf")),
            Some(MediaKind::Binary)
        );
    }

    #[test]
    fn infer_mime_from_filename_covers_extensions_and_paths() {
        assert_eq!(infer_mime_from_filename("photo.PNG"), "image/png");
        assert_eq!(infer_mime_from_filename("a/b.dir/report.pdf"), "application/pdf");
        assert_eq!(infer_mime_from_filename("notes.markdown"), "text/markdown");
        assert_eq!(infer_mime_from_filename("dir.with.dot/readme"), "application/octet-stream");
        assert_eq!(infer_mime_from_filename("archive.zip"), "application/zip");
        assert_eq!(infer_mime_from_filename("unknown.bin"), "application/octet-stream");
    }

    #[test]
    fn blob_ref_omits_none_path_and_round_trips() {
        let bare = BlobRef {
            blob_id: "abc123".to_owned(),
            sha256: "deadbeef".to_owned(),
            name: "doc.pdf".to_owned(),
            mime: "application/pdf".to_owned(),
            size: 42,
            path: None,
        };
        let bare_json = serde_json::to_value(&bare).expect("serialize");
        assert!(bare_json.get("path").is_none());
        let decoded: BlobRef = serde_json::from_value(bare_json).expect("deserialize");
        assert_eq!(decoded, bare);

        let with_path = BlobRef {
            path: Some("/tmp/blobs/abc123-doc.pdf".to_owned()),
            ..bare
        };
        let path_json = serde_json::to_value(&with_path).expect("serialize with path");
        assert_eq!(path_json["path"], "/tmp/blobs/abc123-doc.pdf");
    }
}

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../web"]
pub struct WebAssets;

/// Strictly validates an embedded asset path against traversal (`..`, backslashes,
/// encoded separators, null bytes, or control characters) before looking up in `WebAssets`.
pub fn sanitize_asset_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html".to_string());
    }

    // Reject percent-encoded traversal/separators, backslashes, null bytes, control chars
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.chars().any(|c| c.is_control())
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
    {
        return None;
    }

    let mut clean_segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
            return None;
        }
        clean_segments.push(seg);
    }

    if clean_segments.is_empty() {
        return None;
    }

    Some(clean_segments.join("/"))
}

pub fn serve_embedded_asset(raw_path: &str) -> Response<Body> {
    let Some(clean_path) = sanitize_asset_path(raw_path) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("not found"))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    };

    let Some(asset) = WebAssets::get(&clean_path) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("not found"))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    };

    let mime = mime_guess::from_path(&clean_path).first_or_octet_stream();
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Ok(ct) = HeaderValue::from_str(mime.as_ref()) {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }

    // Ensure service worker and HTML revalidate cleanly
    if clean_path == "sw.js" || clean_path == "index.html" {
        builder = builder.header(header::CACHE_CONTROL, "no-cache");
    } else {
        builder = builder.header(header::CACHE_CONTROL, "public, max-age=300");
    }

    builder
        .body(Body::from(asset.data.into_owned()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

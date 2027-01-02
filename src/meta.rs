// SPDX-License-Identifier: LicenseRef-MITNC-1.0
//! Dynamic per-entity Open Graph and Twitter Card `<meta>` injection for canonical share URLs
//! (`/p/<slug>/`, `/studio/<tab>/`, `/play/`), matching static Pages pre-rendering 1:1.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use cap_std::fs::Dir;
use serde_json::Value;

use crate::{App, Result, blocking, component};

const DEFAULT_SITE_NAME: &str = "BOF3 Studio";

struct PageMeta {
    title: String,
    description: String,
    canonical_path: String,
    bof3_base: &'static str,
    image_path: Option<String>,
}

pub(crate) fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn file_exists(root: &Dir, path: &str) -> bool {
    root.metadata(path).is_ok_and(|m| m.is_file())
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

fn normalize_preview_asset_path(catalog_prefix: &str, manifest_rel: &str, asset_rel: &str) -> Option<String> {
    if asset_rel.starts_with("http://") || asset_rel.starts_with("https://") {
        return Some(asset_rel.to_owned());
    }
    let base_dir = manifest_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let combined = if base_dir.is_empty() { format!("{catalog_prefix}{asset_rel}") } else { format!("{catalog_prefix}{base_dir}/{asset_rel}") };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

fn pick_entry_cover(entry: &Value) -> Option<&str> {
    entry["poster"]
        .as_str()
        .or_else(|| entry["pairs"].as_array().and_then(|pairs| pairs.first()).and_then(|pair| pair["after"].as_str()))
        .or_else(|| entry["after"].as_str())
        .or_else(|| entry["overview"].as_str())
        .or_else(|| entry["zoom"].as_str())
        .or_else(|| entry["before"].as_str())
}

fn fallback_og_index(previews: &Dir) -> Option<String> {
    if file_exists(previews, "og/index.webp") { Some("/og/index.webp".to_owned()) } else { None }
}

fn resolve_preview_track_meta(previews: &Dir, slug: &str, query: &str, site_name: &str) -> PageMeta {
    // 1) Pre-rendered 1200x630 cover `og/<slug>.webp` always takes highest priority.
    let pregenerated_og = if component(slug).is_ok() && file_exists(previews, &format!("og/{slug}.webp")) { Some(format!("/og/{slug}.webp")) } else { None };
    let target_item = query_param(query, "item").map(|raw| raw.rsplit_once('/').map_or(raw, |(_, id)| id));

    let (catalog_prefix, catalog_raw) = if let Some(raw) = crate::read_text(previews, "previews/catalog.json") { ("previews/", Some(raw)) } else { ("", crate::read_text(previews, "catalog.json")) };
    if let Some(raw) = catalog_raw
        && let Ok(doc) = serde_json::from_str::<Value>(&raw)
        && let Some(tracks) = doc["tracks"].as_array()
        && let Some(track) = tracks.iter().find(|t| t["id"].as_str() == Some(slug))
    {
        let title = track["title"].as_str().unwrap_or(slug);
        let summary = track["summary"].as_str().unwrap_or("Interactive visual comparison and preview track.");
        let mut image_path = pregenerated_og;
        if image_path.is_none()
            && let Some(manifest_rel) = track["manifest"].as_str()
        {
            let manifest_path = format!("{catalog_prefix}{manifest_rel}");
            if let Some(mraw) = crate::read_text(previews, &manifest_path)
                && let Ok(mdoc) = serde_json::from_str::<Value>(&mraw)
                && let Some(entries) = mdoc["entries"].as_array()
            {
                let selected = target_item.and_then(|id| entries.iter().find(|e| e["id"].as_str() == Some(id))).or_else(|| entries.first());
                if let Some(entry) = selected
                    && let Some(rel) = pick_entry_cover(entry)
                {
                    image_path = normalize_preview_asset_path(catalog_prefix, manifest_rel, rel);
                }
            }
        }
        if image_path.is_none() {
            image_path = fallback_og_index(previews);
        }
        return PageMeta { title: format!("{title} | {site_name}"), description: summary.to_owned(), canonical_path: format!("/p/{slug}/"), bof3_base: "../../", image_path };
    }
    PageMeta {
        title: format!("{slug} | {site_name}"),
        description: format!("Interactive preview track {slug} on {site_name}."),
        canonical_path: format!("/p/{slug}/"),
        bof3_base: "../../",
        image_path: pregenerated_og.or_else(|| fallback_og_index(previews)),
    }
}

fn origin_base(public_url: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(url) = public_url.map(str::trim).filter(|u| !u.is_empty()) {
        return url.trim_end_matches('/').to_owned();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|p| p.eq_ignore_ascii_case("https") || p.eq_ignore_ascii_case("http"))
        .unwrap_or("http");
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).map(str::trim).filter(|h| !h.is_empty()).unwrap_or("localhost");
    format!("{proto}://{host}")
}

struct AttrSpan {
    name_start: usize,
    name_end: usize,
    val_start: usize,
    val_end: usize,
    has_value: bool,
}

fn is_html_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
}

fn scan_tag_end(bytes: &[u8], start: usize) -> usize {
    if bytes[start..].starts_with(b"<!--") {
        let mut i = start + 4;
        while i + 2 < bytes.len() {
            if &bytes[i..i + 3] == b"-->" {
                return i + 3;
            }
            i += 1;
        }
        return bytes.len();
    }
    let mut quote: Option<u8> = None;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
        i += 1;
    }
    bytes.len()
}

fn find_raw_close_tag(bytes: &[u8], from: usize, tag_name: &[u8]) -> Option<usize> {
    let needle_len = 2 + tag_name.len();
    let mut i = from;
    while i + needle_len <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + needle_len].eq_ignore_ascii_case(tag_name)
            && bytes.get(i + needle_len).is_none_or(|&b| b == b'>' || b == b'/' || is_html_space(b))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_closing_tag(tag: &str, expected: &str) -> bool {
    let bytes = tag.as_bytes();
    if bytes.len() < 3 + expected.len() || !bytes.starts_with(b"</") {
        return false;
    }
    let after = 2 + expected.len();
    bytes[2..after].eq_ignore_ascii_case(expected.as_bytes()) && matches!(bytes[after], b'>' | b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
}

fn skip_html_space(bytes: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && is_html_space(bytes[i]) {
        i += 1;
    }
    i
}

fn parse_tag_name_and_bounds(tag: &str) -> Option<(String, bool, usize, usize)> {
    let bytes = tag.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' || *bytes.last()? != b'>' || !bytes[1].is_ascii_alphabetic() {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() - 1 && !matches!(bytes[i], b'/' | b'>') && !is_html_space(bytes[i]) {
        i += 1;
    }
    let name = tag[1..i].to_ascii_lowercase();
    let mut end_before_gt = bytes.len() - 1;
    while end_before_gt > i && is_html_space(bytes[end_before_gt - 1]) {
        end_before_gt -= 1;
    }
    let self_closing = end_before_gt > i && bytes[end_before_gt - 1] == b'/';
    let inner_end = if self_closing { end_before_gt - 1 } else { end_before_gt };
    Some((name, self_closing, i, inner_end))
}

fn parse_attr_value(bytes: &[u8], start: usize, inner_end: usize) -> (usize, usize, usize) {
    if start < inner_end && (bytes[start] == b'"' || bytes[start] == b'\'') {
        let quote = bytes[start];
        let val_start = start + 1;
        let mut i = val_start;
        while i < inner_end && bytes[i] != quote {
            i += 1;
        }
        let next = if i < inner_end && bytes[i] == quote { i + 1 } else { i };
        return (val_start, i, next);
    }
    let mut i = start;
    while i < inner_end && !is_html_space(bytes[i]) {
        i += 1;
    }
    (start, i, i)
}

fn parse_attr_span(bytes: &[u8], mut i: usize, inner_end: usize) -> Option<(AttrSpan, usize)> {
    while i < inner_end && (is_html_space(bytes[i]) || bytes[i] == b'/') {
        i += 1;
    }
    if i >= inner_end {
        return None;
    }
    let name_start = i;
    while i < inner_end && !matches!(bytes[i], b'=' | b'/') && !is_html_space(bytes[i]) {
        i += 1;
    }
    let name_end = i;
    if name_start == name_end {
        return parse_attr_span(bytes, i + 1, inner_end);
    }
    i = skip_html_space(bytes, i, inner_end);
    if i < inner_end && bytes[i] == b'=' {
        let val_pos = skip_html_space(bytes, i + 1, inner_end);
        let (val_start, val_end, next) = parse_attr_value(bytes, val_pos, inner_end);
        return Some((AttrSpan { name_start, name_end, val_start, val_end, has_value: true }, next));
    }
    Some((AttrSpan { name_start, name_end, val_start: name_end, val_end: name_end, has_value: false }, i))
}

fn parse_start_tag(tag: &str) -> Option<(String, bool, Vec<AttrSpan>)> {
    let (name, self_closing, mut i, inner_end) = parse_tag_name_and_bounds(tag)?;
    let bytes = tag.as_bytes();
    let mut attrs = Vec::new();
    while let Some((span, next)) = parse_attr_span(bytes, i, inner_end) {
        attrs.push(span);
        i = next;
    }
    Some((name, self_closing, attrs))
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn should_strip_meta_or_canonical(tag: &str, name: &str, attrs: &[AttrSpan]) -> bool {
    if name == "meta" {
        return attrs.iter().filter(|a| a.has_value).any(|attr| {
            let attr_name = &tag[attr.name_start..attr.name_end];
            let val = tag[attr.val_start..attr.val_end].trim();
            if attr_name.eq_ignore_ascii_case("property") {
                starts_with_ignore_ascii_case(val, "og:") || starts_with_ignore_ascii_case(val, "twitter:")
            } else if attr_name.eq_ignore_ascii_case("name") {
                val.eq_ignore_ascii_case("description") || val.eq_ignore_ascii_case("bof3-base") || starts_with_ignore_ascii_case(val, "twitter:") || starts_with_ignore_ascii_case(val, "og:")
            } else {
                false
            }
        });
    }
    if name == "link" {
        return attrs.iter().filter(|a| a.has_value).any(|attr| {
            let attr_name = &tag[attr.name_start..attr.name_end];
            if !attr_name.eq_ignore_ascii_case("rel") {
                return false;
            }
            tag[attr.val_start..attr.val_end].split_ascii_whitespace().any(|tok| tok.eq_ignore_ascii_case("canonical"))
        });
    }
    false
}

fn rewrite_relative_tag_urls(tag: &str, attrs: &[AttrSpan]) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    for attr in attrs {
        if !attr.has_value {
            continue;
        }
        let attr_name = &tag[attr.name_start..attr.name_end];
        if !attr_name.eq_ignore_ascii_case("src") && !attr_name.eq_ignore_ascii_case("href") && !attr_name.eq_ignore_ascii_case("poster") {
            continue;
        }
        let val = &tag[attr.val_start..attr.val_end];
        if let Some(rest) = val.strip_prefix("./")
            && !rest.starts_with('/')
        {
            if out.is_empty() {
                out.reserve(tag.len());
            }
            out.push_str(&tag[cursor..attr.val_start]);
            out.push('/');
            out.push_str(rest);
            cursor = attr.val_end;
        }
    }
    if cursor == 0 {
        return tag.to_owned();
    }
    out.push_str(&tag[cursor..]);
    out
}

fn inject_meta_tags(html: &str, meta: &PageMeta, site_name: &str, origin: &str) -> String {
    let title = escape_html(&meta.title);
    let desc = escape_html(&meta.description);
    let site = escape_html(site_name);
    let canonical = escape_html(&format!("{origin}{}", meta.canonical_path));
    let image_url = meta.image_path.as_deref().map(|p| if p.starts_with("http://") || p.starts_with("https://") { escape_html(p) } else { escape_html(&format!("{origin}{p}")) });

    let mut block = format!(
        "\n<meta name=\"bof3-base\" content=\"{}\" />\
         \n<link rel=\"canonical\" href=\"{canonical}\" />\
         \n<meta name=\"description\" content=\"{desc}\" />\
         \n<meta property=\"og:type\" content=\"website\" />\
         \n<meta property=\"og:site_name\" content=\"{site}\" />\
         \n<meta property=\"og:title\" content=\"{title}\" />\
         \n<meta property=\"og:description\" content=\"{desc}\" />\
         \n<meta property=\"og:url\" content=\"{canonical}\" />\
         \n<meta name=\"twitter:card\" content=\"summary_large_image\" />\
         \n<meta name=\"twitter:title\" content=\"{title}\" />\
         \n<meta name=\"twitter:description\" content=\"{desc}\" />",
        meta.bof3_base
    );
    if let Some(img) = image_url {
        block.push_str(&format!("\n<meta property=\"og:image\" content=\"{img}\" />\n<meta name=\"twitter:image\" content=\"{img}\" />"));
    }

    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + block.len() + 64);
    let mut i = 0;
    let mut replaced_title = false;
    let mut injected = false;

    while i < bytes.len() {
        let Some(rel_lt) = html[i..].find('<') else {
            out.push_str(&html[i..]);
            break;
        };
        let tag_start = i + rel_lt;
        out.push_str(&html[i..tag_start]);
        let tag_end = scan_tag_end(bytes, tag_start);
        let tag = &html[tag_start..tag_end];

        if bytes[tag_start..].starts_with(b"<!--") {
            out.push_str(tag);
            i = tag_end;
            continue;
        }

        if !injected && is_closing_tag(tag, "head") {
            if !replaced_title {
                out.push_str(&format!("\n<title>{title}</title>"));
                replaced_title = true;
            }
            out.push_str(&block);
            out.push('\n');
            out.push_str(tag);
            injected = true;
            i = tag_end;
            continue;
        }

        if let Some((name, self_closing, attrs)) = parse_start_tag(tag) {
            if name == "title"
                && !self_closing
                && let Some(close_start) = find_raw_close_tag(bytes, tag_end, b"title")
            {
                let close_end = scan_tag_end(bytes, close_start);
                out.push_str(&format!("<title>{title}</title>"));
                replaced_title = true;
                i = close_end;
                continue;
            }

            if should_strip_meta_or_canonical(tag, &name, &attrs) {
                let line_start = out.rfind('\n').map_or(0, |p| p + 1);
                let only_ws_before = out[line_start..].bytes().all(|b| matches!(b, b' ' | b'\t'));
                if only_ws_before {
                    if html[tag_end..].starts_with("\r\n") {
                        out.truncate(line_start);
                        i = tag_end + 2;
                        continue;
                    }
                    if html[tag_end..].starts_with('\n') {
                        out.truncate(line_start);
                        i = tag_end + 1;
                        continue;
                    }
                }
                i = tag_end;
                continue;
            }

            out.push_str(&rewrite_relative_tag_urls(tag, &attrs));
            i = tag_end;

            if !self_closing
                && (name == "script" || name == "style")
                && let Some(close_start) = find_raw_close_tag(bytes, tag_end, name.as_bytes())
            {
                let close_end = scan_tag_end(bytes, close_start);
                out.push_str(&html[tag_end..close_end]);
                i = close_end;
            }
            continue;
        }

        out.push_str(tag);
        i = tag_end;
    }

    if !injected {
        if !replaced_title {
            block.insert_str(0, &format!("\n<title>{title}</title>"));
        }
        out.push_str(&block);
    }

    out
}

fn render_html_page_with_origin(app: &crate::Server, headers: &HeaderMap, meta: PageMeta, configured_origin: Option<&str>) -> Result<Response> {
    let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let index_html = crate::read_text(previews, "index.html").ok_or(StatusCode::NOT_FOUND)?;
    let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
    let origin = origin_base(configured_origin, headers);
    let rendered = inject_meta_tags(&index_html, &meta, site_name, &origin);
    let mut resp = (StatusCode::OK, rendered).into_response();
    let out = resp.headers_mut();
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, no-cache"));
    Ok(resp)
}

fn render_html_page(app: &crate::Server, headers: &HeaderMap, meta: PageMeta) -> Result<Response> {
    render_html_page_with_origin(app, headers, meta, app.config.public_url.as_deref())
}

pub(crate) async fn preview_entity(State(app): State<App>, Path(slug): Path<String>, uri: Uri, headers: HeaderMap, public_origin: Option<axum::Extension<crate::PublicOrigin>>) -> Result<Response> {
    let query = uri.query().unwrap_or("").to_owned();
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
        let meta = resolve_preview_track_meta(previews, &slug, &query, site_name);
        let configured_origin = if public_origin.is_some() { app.config.public_site_url.as_deref() } else { app.config.public_url.as_deref() };
        render_html_page_with_origin(&app, &headers, meta, configured_origin)
    })
    .await
}

fn resolve_site_name(app: &App) -> &str {
    app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME)
}

fn resolve_og_image(previews: &Dir, candidates: &[String]) -> Option<String> {
    candidates.iter().find(|rel| file_exists(previews, rel)).map(|rel| format!("/{rel}")).or_else(|| fallback_og_index(previews))
}

struct StaticPage {
    title_prefix: &'static str,
    description: &'static str,
    canonical_path: &'static str,
    og_rel: &'static str,
}

async fn render_static_page(app: App, headers: HeaderMap, spec: StaticPage, public_origin: Option<axum::Extension<crate::PublicOrigin>>) -> Result<Response> {
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = resolve_site_name(&app);
        let image_path = resolve_og_image(previews, &[spec.og_rel.to_owned()]);
        let meta =
            PageMeta { title: format!("{} | {site_name}", spec.title_prefix), description: spec.description.to_owned(), canonical_path: spec.canonical_path.to_owned(), bof3_base: "../", image_path };
        if public_origin.is_some() { render_html_page_with_origin(&app, &headers, meta, app.config.public_site_url.as_deref()) } else { render_html_page(&app, &headers, meta) }
    })
    .await
}

pub(crate) async fn studio_root(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    render_static_page(
        app,
        headers,
        StaticPage {
            title_prefix: "Workbench",
            description: "Unified browser Studio for Breath of Fire III assets, mods, shaders, and live WebAssembly runtime.",
            canonical_path: "/studio/",
            og_rel: "og/studio.webp",
        },
        None,
    )
    .await
}

pub(crate) async fn studio_tab(State(app): State<App>, Path(tab): Path<String>, headers: HeaderMap) -> Result<Response> {
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = resolve_site_name(&app);
        let mut candidates = Vec::with_capacity(2);
        if component(&tab).is_ok() {
            candidates.push(format!("og/{tab}.webp"));
        }
        candidates.push("og/studio.webp".to_owned());
        let image_path = resolve_og_image(previews, &candidates);
        let meta = PageMeta {
            title: if tab == "engine" { format!("Fields & scripts | {site_name}") } else { format!("{tab} Studio | {site_name}") },
            description: format!("Authoring workspace for {tab} in {site_name}."),
            canonical_path: format!("/studio/{tab}/"),
            bof3_base: "../../",
            image_path,
        };
        render_html_page(&app, &headers, meta)
    })
    .await
}

pub(crate) async fn play_page(State(app): State<App>, headers: HeaderMap, public_origin: Option<axum::Extension<crate::PublicOrigin>>) -> Result<Response> {
    render_static_page(
        app,
        headers,
        StaticPage {
            title_prefix: "Play in Browser",
            description: "Run the latest WebAssembly engine build directly in your browser with local disc streaming and mod packs.",
            canonical_path: "/play/",
            og_rel: "og/play.webp",
        },
        public_origin,
    )
    .await
}

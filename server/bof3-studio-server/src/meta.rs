//! Dynamic per-entity Open Graph and Twitter Card `<meta>` injection for canonical share URLs
//! (`/p/<slug>/`, `/studio/<tab>/`, `/play/`), matching static Pages pre-rendering 1:1.

use std::io::Read;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use cap_std::fs::Dir;
use serde_json::Value;

use crate::{App, Result, blocking, component, open};

const DEFAULT_SITE_NAME: &str = "BOF3 Studio & Previews";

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

fn read_text_file(root: &Dir, path: &str) -> Option<String> {
    let mut file = open(root, path).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    Some(text)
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

fn normalize_preview_asset_path(manifest_rel: &str, asset_rel: &str) -> Option<String> {
    if asset_rel.starts_with("http://") || asset_rel.starts_with("https://") {
        return Some(asset_rel.to_owned());
    }
    let base_dir = manifest_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let combined = if base_dir.is_empty() { format!("previews/{asset_rel}") } else { format!("previews/{base_dir}/{asset_rel}") };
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

    let catalog_raw = read_text_file(previews, "previews/catalog.json").or_else(|| read_text_file(previews, "catalog.json"));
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
            let manifest_path = format!("previews/{manifest_rel}");
            if let Some(mraw) = read_text_file(previews, &manifest_path)
                && let Ok(mdoc) = serde_json::from_str::<Value>(&mraw)
                && let Some(entries) = mdoc["entries"].as_array()
            {
                let selected = target_item.and_then(|id| entries.iter().find(|e| e["id"].as_str() == Some(id))).or_else(|| entries.first());
                if let Some(entry) = selected
                    && let Some(rel) = pick_entry_cover(entry)
                {
                    image_path = normalize_preview_asset_path(manifest_rel, rel);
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

    let with_title = if let (Some(start), Some(end)) = (html.find("<title>"), html.find("</title>"))
        && start < end
    {
        format!("{}<title>{title}</title>{}", &html[..start], &html[end + "</title>".len()..])
    } else {
        block.insert_str(0, &format!("\n<title>{title}</title>"));
        html.to_owned()
    };

    if let Some(pos) = with_title.find("</head>") { format!("{}{block}\n{}", &with_title[..pos], &with_title[pos..]) } else { format!("{with_title}{block}") }
}

fn render_html_page(app: &crate::Server, headers: &HeaderMap, meta: PageMeta) -> Result<Response> {
    let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let index_html = read_text_file(previews, "index.html").ok_or(StatusCode::NOT_FOUND)?;
    let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
    let origin = origin_base(app.config.public_url.as_deref(), headers);
    let rendered = inject_meta_tags(&index_html, &meta, site_name, &origin);
    let mut resp = (StatusCode::OK, rendered).into_response();
    let out = resp.headers_mut();
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, no-cache"));
    Ok(resp)
}

pub(crate) async fn preview_entity(State(app): State<App>, Path(slug): Path<String>, uri: Uri, headers: HeaderMap) -> Result<Response> {
    let query = uri.query().unwrap_or("").to_owned();
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
        let meta = resolve_preview_track_meta(previews, &slug, &query, site_name);
        render_html_page(&app, &headers, meta)
    })
    .await
}

pub(crate) async fn studio_root(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
        let image_path = if file_exists(previews, "og/studio.webp") { Some("/og/studio.webp".to_owned()) } else { fallback_og_index(previews) };
        let meta = PageMeta {
            title: format!("Studio Workbench | {site_name}"),
            description: "Unified browser Studio for Breath of Fire III assets, mods, shaders, and live WebAssembly runtime.".to_owned(),
            canonical_path: "/studio/".to_owned(),
            bof3_base: "../",
            image_path,
        };
        render_html_page(&app, &headers, meta)
    })
    .await
}

pub(crate) async fn studio_tab(State(app): State<App>, Path(tab): Path<String>, headers: HeaderMap) -> Result<Response> {
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
        let image_path = if component(&tab).is_ok() && file_exists(previews, &format!("og/{tab}.webp")) {
            Some(format!("/og/{tab}.webp"))
        } else if file_exists(previews, "og/studio.webp") {
            Some("/og/studio.webp".to_owned())
        } else {
            fallback_og_index(previews)
        };
        let meta = PageMeta {
            title: format!("{tab} Studio | {site_name}"),
            description: format!("Authoring workspace for {tab} in {site_name}."),
            canonical_path: format!("/studio/{tab}/"),
            bof3_base: "../../",
            image_path,
        };
        render_html_page(&app, &headers, meta)
    })
    .await
}

pub(crate) async fn play_page(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    blocking(move || {
        let previews = app.previews.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let site_name = app.config.site_name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_SITE_NAME);
        let image_path = if file_exists(previews, "og/play.webp") { Some("/og/play.webp".to_owned()) } else { fallback_og_index(previews) };
        let meta = PageMeta {
            title: format!("Play in Browser | {site_name}"),
            description: "Run the latest WebAssembly engine build directly in your browser with local disc streaming and mod packs.".to_owned(),
            canonical_path: "/play/".to_owned(),
            bof3_base: "../",
            image_path,
        };
        render_html_page(&app, &headers, meta)
    })
    .await
}

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use cap_std::fs::Dir;
use futures_util::{StreamExt, stream};
use headers::{AcceptRanges, ContentLength, ContentRange, ContentType, ETag, HeaderMapExt, IfNoneMatch, IfRange};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;
use zip::{ZipArchive, result::ZipError};

use crate::{App, Result, Server, blocking, component, open, relative, status};

fn archive(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("zip") || ext.eq_ignore_ascii_case("pk4"))
}

fn listing(root: Option<&Dir>, packs: bool) -> Result<Vec<String>> {
    let Some(root) = root else { return Ok(Vec::new()) };
    let mut names = Vec::new();
    for entry in root.entries().map_err(status)? {
        let entry = entry.map_err(status)?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        let kind = entry.file_type().map_err(status)?;
        if component(&name).is_ok() && (kind.is_dir() || (kind.is_file() && (!packs || archive(&name)))) {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

pub(crate) async fn packs(State(app): State<App>) -> Result<Json<Value>> {
    let packs = blocking(move || listing(app.mods.as_ref(), true)).await?;
    Ok(Json(json!({"packs": packs})))
}

pub(crate) fn default_engine_name(app: &Server) -> Result<Option<String>> {
    let names: Vec<String> = listing(app.engines.as_ref(), false)?.into_iter().filter(|name| name != "latest").collect();
    if names.is_empty() {
        return Ok(None);
    }
    if let Some(configured) = app.config.default_engine.as_deref()
        && names.iter().any(|name| name == configured)
    {
        return Ok(Some(configured.to_owned()));
    }
    if names.iter().any(|name| name == "bof3-enhanced") {
        return Ok(Some("bof3-enhanced".to_owned()));
    }
    Ok(names.into_iter().next())
}

pub(crate) async fn engines(State(app): State<App>) -> Result<Json<Value>> {
    blocking(move || {
        let names: Vec<String> = listing(app.engines.as_ref(), false)?.into_iter().filter(|name| name != "latest").collect();
        let default = default_engine_name(&app)?;
        let latest = default.as_ref().map(|_| "/engines/latest/");
        let entries: Vec<Value> = names
            .iter()
            .map(|name| {
                json!({
                    "id": name,
                    "label": name,
                    "url": format!("/engines/{name}/"),
                    "latest": default.as_deref() == Some(name.as_str()),
                })
            })
            .collect();
        Ok(Json(json!({
            "engines": names,
            "default": default,
            "latest": latest,
            "entries": entries,
        })))
    })
    .await
}

#[derive(Clone)]
pub(crate) struct Compressible;

// Identifying an open file revision must never require reading the video before a seek.
fn file_tag(file: &File) -> Result<ETag> {
    let meta = file.metadata().map_err(status)?;
    let modified = meta.modified().map_err(status)?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        format!("{:x}-{:x}-{:x}-{:x}", meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let id = meta.created().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default().as_nanos();
    Ok(format!(r#""{id}-{modified:x}-{:x}""#, meta.len()).parse().expect("file revision"))
}

// Strong validators identify the selected representation, including its content coding.
pub(crate) async fn revalidate(request: Request, next: Next) -> Response {
    let condition = request.headers().typed_get::<IfNoneMatch>();
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let Some(mut tag) = headers.typed_get::<ETag>() else { return response };
    if let Some(encoding) = headers.get(header::CONTENT_ENCODING) {
        let base = headers[header::ETAG].to_str().unwrap().trim_end_matches('"');
        tag = format!(r#"{base}-{}""#, encoding.to_str().unwrap()).parse().unwrap();
        headers.typed_insert(tag.clone());
    }
    if condition.is_some_and(|value| !value.precondition_passes(&tag)) {
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::CONTENT_RANGE);
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        *response.body_mut() = Body::empty();
    }
    response
}

fn static_file(root: Option<&Dir>, path: &str, mut headers: HeaderMap, private: bool) -> Result<Response> {
    let file = open(root.ok_or(StatusCode::NOT_FOUND)?, path)?;
    let tag = file_tag(&file)?;
    let range = headers.contains_key(header::RANGE);
    if headers.contains_key(header::IF_RANGE) && headers.typed_get::<IfRange>().is_none_or(|value| value.is_modified(Some(&tag), None)) {
        headers.remove(header::RANGE);
    }
    let mut response = serve_file(file, &headers)?;
    let ext = path.rsplit_once('.').map_or("", |(_, suffix)| suffix).to_ascii_lowercase();
    let immutable = path.starts_with("assets/");
    let cache = if private {
        "private, no-store"
    } else if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "public, no-cache"
    };
    let out = response.headers_mut();
    out.typed_insert(tag);
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    out.insert(header::CONTENT_TYPE, HeaderValue::from_str(mime_guess::from_path(path).first_or_octet_stream().as_ref()).unwrap());
    if !range && matches!(ext.as_str(), "html" | "js" | "css" | "json" | "svg" | "wasm") {
        response.extensions_mut().insert(Compressible);
    }
    Ok(response)
}

pub(crate) async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

pub(crate) async fn engine(State(app): State<App>, Path(path): Path<String>, uri: Uri, headers: HeaderMap) -> Result<Response> {
    let has_trailing_slash = path.ends_with('/');
    let trimmed = path.trim_end_matches('/').to_owned();
    let query = uri.query().map(str::to_owned);
    blocking(move || {
        let root = app.engines.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        relative(&trimmed)?;
        let fs_path = if (trimmed == "latest" || trimmed.starts_with("latest/")) && root.metadata("latest").is_err() {
            let default = default_engine_name(&app)?.ok_or(StatusCode::NOT_FOUND)?;
            if trimmed == "latest" { default } else { format!("{default}/{}", &trimmed["latest/".len()..]) }
        } else {
            trimmed.clone()
        };
        let meta = root.metadata(&fs_path).map_err(status)?;
        if meta.is_dir() {
            if !has_trailing_slash {
                let mut location = format!("/engines/{trimmed}/");
                if let Some(q) = query.as_deref().filter(|q| !q.is_empty()) {
                    location.push('?');
                    location.push_str(q);
                }
                let value = HeaderValue::from_str(&location).map_err(|_| StatusCode::BAD_REQUEST)?;
                return Ok((StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, value)]).into_response());
            }
            let index_path = format!("{fs_path}/index.html");
            return static_file(Some(root), &index_path, headers, false);
        }
        static_file(Some(root), &fs_path, headers, false)
    })
    .await
}

pub(crate) async fn index(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    blocking(move || static_file(app.previews.as_ref(), "index.html", headers, false)).await
}

pub(crate) async fn preview(State(app): State<App>, Path(path): Path<String>, headers: HeaderMap) -> Result<Response> {
    blocking(move || static_file(app.previews.as_ref(), &path, headers, false)).await
}

pub(crate) async fn private_preview(State(app): State<App>, Path(path): Path<String>, headers: HeaderMap) -> Result<Response> {
    blocking(move || static_file(app.private.as_ref(), &path, headers, true)).await
}

type Pack = ZipArchive<BufReader<File>>;

fn open_zip(root: &Dir, name: &str) -> Result<Pack> {
    ZipArchive::new(BufReader::new(open(root, name)?)).map_err(zip_status)
}

fn zip_status(error: ZipError) -> StatusCode {
    match error {
        ZipError::FileNotFound => StatusCode::NOT_FOUND,
        ZipError::Io(error) => status(error),
        _ => StatusCode::BAD_REQUEST,
    }
}

#[derive(serde::Serialize)]
struct Entry {
    path: String,
    size: u64,
}

fn index_directory(root: &Dir, pack: &str, files: &mut Vec<Entry>) -> Result<()> {
    // Pending paths keep wide directory trees from exhausting file descriptors.
    let mut pending = vec![pack.to_owned()];
    while let Some(prefix) = pending.pop() {
        let dir = root.open_dir(&prefix).map_err(status)?;
        for item in dir.entries().map_err(status)? {
            let item = item.map_err(status)?;
            let Ok(name) = item.file_name().into_string() else { continue };
            if component(&name).is_err() {
                continue;
            }
            let path = format!("{prefix}/{name}");
            let kind = item.file_type().map_err(status)?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                files.push(Entry { path, size: item.metadata().map_err(status)?.len() });
            }
        }
    }
    Ok(())
}

fn index_zip(root: &Dir, pack: &str, files: &mut Vec<Entry>) -> Result<()> {
    let zip = open_zip(root, pack)?;
    for index in 0..zip.len() {
        let item = zip.by_index_data(index).map_err(zip_status)?;
        let name = item.name().map_err(zip_status)?;
        if item.is_file() && item.enclosed_name().is_some() && relative(&name).is_ok() {
            files.push(Entry { path: format!("{pack}/{name}"), size: item.size() });
        }
    }
    Ok(())
}

fn vfs_source(app: &Server) -> Option<(&Dir, bool)> {
    app.vfs.as_ref().map(|root| (root, true)).or_else(|| app.mods.as_ref().map(|root| (root, false)))
}

fn index_root(root: &Dir, allow_root_files: bool, files: &mut Vec<Entry>) -> Result<()> {
    for entry in root.entries().map_err(status)? {
        let entry = entry.map_err(status)?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if component(&name).is_err() {
            continue;
        }
        let kind = entry.file_type().map_err(status)?;
        if kind.is_dir() {
            index_directory(root, &name, files)?;
        } else if kind.is_file() {
            if archive(&name) {
                index_zip(root, &name, files)?;
            } else if allow_root_files {
                files.push(Entry { path: name, size: entry.metadata().map_err(status)?.len() });
            }
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub(crate) struct Index {
    files: Vec<Entry>,
}

pub(crate) async fn index_files(State(app): State<App>) -> Result<Json<Index>> {
    blocking(move || {
        let mut files = Vec::new();
        if let Some((root, allow_root_files)) = vfs_source(&app) {
            index_root(root, allow_root_files, &mut files)?;
        }
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(Json(Index { files }))
    })
    .await
}

fn serve_file(mut file: File, headers: &HeaderMap) -> Result<Response> {
    transfer(headers, file.metadata().map_err(status)?.len(), move |offset, len| {
        file.seek(SeekFrom::Start(offset)).map_err(status)?;
        let reader = tokio::fs::File::from_std(file).take(len);
        Ok(Body::from_stream(ReaderStream::with_capacity(reader, 65536)))
    })
}

fn serve_pack_entry(root: &Dir, pack: &str, path: &str, headers: &HeaderMap) -> Result<Response> {
    component(pack)?;
    relative(path)?;
    let kind = root.symlink_metadata(pack).map_err(status)?.file_type();
    if kind.is_symlink() {
        return Err(StatusCode::FORBIDDEN);
    }
    if kind.is_dir() {
        let file = open(&root.open_dir(pack).map_err(status)?, path)?;
        return serve_file(file, headers);
    }
    if !kind.is_file() || !archive(pack) {
        return Err(StatusCode::NOT_FOUND);
    }

    let mut zip = open_zip(root, pack)?;
    let index = zip.index_for_name(path).ok_or(StatusCode::NOT_FOUND)?;
    let entry = zip.by_index(index).map_err(zip_status)?;
    if !entry.is_file() || entry.enclosed_name().is_none() || entry.name().map_err(zip_status)? != path {
        return Err(StatusCode::FORBIDDEN);
    }
    let size = entry.size();
    let stored = entry.compression() == zip::CompressionMethod::Stored;
    drop(entry);
    transfer(headers, size, move |offset, len| Ok(stream_entry(zip, index, stored, offset, len)))
}

fn serve_entry(root: &Dir, allow_root_files: bool, path: &str, headers: &HeaderMap) -> Result<Response> {
    relative(path)?;
    let Some((head, tail)) = path.split_once('/') else {
        if !allow_root_files {
            return Err(StatusCode::NOT_FOUND);
        }
        let kind = root.symlink_metadata(path).map_err(status)?.file_type();
        if kind.is_symlink() {
            return Err(StatusCode::FORBIDDEN);
        }
        if !kind.is_file() || archive(path) {
            return Err(StatusCode::NOT_FOUND);
        }
        return serve_file(open(root, path)?, headers);
    };
    serve_pack_entry(root, head, tail, headers)
}

pub(crate) async fn asset(State(app): State<App>, Path((pack, path)): Path<(String, String)>, headers: HeaderMap) -> Result<Response> {
    component(&pack)?;
    relative(&path)?;
    blocking(move || {
        let root = app.mods.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        serve_pack_entry(root, &pack, &path, &headers)
    })
    .await
}

pub(crate) async fn vfs_entry(State(app): State<App>, Path(path): Path<String>, headers: HeaderMap) -> Result<Response> {
    relative(&path)?;
    blocking(move || {
        let (root, allow_root_files) = vfs_source(&app).ok_or(StatusCode::NOT_FOUND)?;
        serve_entry(root, allow_root_files, &path, &headers)
    })
    .await
}

fn transfer(headers: &HeaderMap, size: u64, body: impl FnOnce(u64, u64) -> Result<Body>) -> Result<Response> {
    let mut out = HeaderMap::new();
    out.typed_insert(AcceptRanges::bytes());
    out.typed_insert(ContentType::octet_stream());
    let (code, offset, len) = if headers.contains_key(header::RANGE) {
        let Some(range) = crate::disc::single_range(headers, size) else {
            out.typed_insert(ContentRange::unsatisfied_bytes(size));
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, out).into_response());
        };
        out.typed_insert(ContentRange::bytes(range.clone(), size).expect("validated byte range"));
        (StatusCode::PARTIAL_CONTENT, *range.start(), range.end() - range.start() + 1)
    } else {
        (StatusCode::OK, 0, size)
    };
    out.typed_insert(ContentLength(len));
    Ok((code, out, body(offset, len)?).into_response())
}

// A ZipFile borrows the archive. Keep both on the worker, with backpressure from the HTTP body.
fn stream_entry(mut zip: Pack, index: usize, stored: bool, offset: u64, len: u64) -> Body {
    let (chunks, receiver) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let result = if stored {
            zip.by_index_seek(index).map_err(io::Error::from).and_then(|mut entry| {
                entry.seek(SeekFrom::Start(offset))?;
                pump(entry, 0, len, &chunks)
            })
        } else {
            zip.by_index(index).map_err(io::Error::from).and_then(|entry| pump(entry, offset, len, &chunks))
        };
        if let Err(error) = result {
            let _ = chunks.blocking_send(Err(error));
        }
    });
    Body::from_stream(stream::unfold(receiver, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }).fuse())
}

fn pump(mut reader: impl Read, mut skip: u64, mut len: u64, chunks: &mpsc::Sender<io::Result<Vec<u8>>>) -> io::Result<()> {
    // Deflate requires decoding the prefix. Stop as soon as the range ends or the client leaves.
    let mut data = vec![0; 65536];
    while len > 0 && !chunks.is_closed() {
        let n = (skip + len).min(data.len() as u64) as usize;
        reader.read_exact(&mut data[..n])?;
        if skip >= n as u64 {
            skip -= n as u64;
            continue;
        }
        let payload = &data[skip as usize..n];
        skip = 0;
        len -= payload.len() as u64;
        if chunks.blocking_send(Ok(payload.to_vec())).is_err() {
            break;
        }
    }
    Ok(())
}

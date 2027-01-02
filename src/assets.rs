// SPDX-License-Identifier: LicenseRef-MITNC-1.0
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Request, State};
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

use crate::{App, PublicOrigin, Result, Server, blocking, component, open, relative, status};

pub(crate) fn archive(name: &str) -> bool {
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

pub(crate) struct CachedEngines {
    modified_nanos: u128,
    names: Arc<[String]>,
}

/// Lists only runnable WebAssembly engine directories (subdirectories containing `index.html`),
/// filtering out bare `.wasm` files and the `latest` alias.
fn scan_runnable_engines(root: &Dir) -> Result<(Vec<String>, bool)> {
    let mut names = Vec::new();
    let mut all_ready = true;
    for entry in root.entries().map_err(status)? {
        let entry = entry.map_err(status)?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name == "latest" || component(&name).is_err() {
            continue;
        }
        let kind = entry.file_type().map_err(status)?;
        if kind.is_dir() {
            if root.open_dir(&name).and_then(|d| d.metadata("index.html")).is_ok_and(|m| m.is_file()) {
                names.push(name);
            } else {
                all_ready = false;
            }
        }
    }
    names.sort_unstable();
    Ok((names, all_ready))
}

pub(crate) fn runnable_engines(app: &Server) -> Result<Arc<[String]>> {
    let Some(root) = app.engines.as_ref() else {
        return Ok(Arc::from([]));
    };
    let modified = root.metadata(".").ok().and_then(|m| m.modified().ok()).map(|t| t.into_std().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    if let Some(stamp) = modified
        && let Ok(guard) = app.engines_cache.read()
        && let Some(cached) = guard.as_ref()
        && cached.modified_nanos == stamp
    {
        return Ok(Arc::clone(&cached.names));
    }
    let (list, all_ready) = scan_runnable_engines(root)?;
    let names: Arc<[String]> = Arc::from(list);
    if all_ready
        && let Some(stamp) = modified
        && let Ok(mut guard) = app.engines_cache.write()
    {
        *guard = Some(CachedEngines { modified_nanos: stamp, names: Arc::clone(&names) });
    }
    Ok(names)
}

pub(crate) async fn packs(State(app): State<App>) -> Result<Json<Value>> {
    let packs = blocking(move || listing(app.mods.as_ref(), true)).await?;
    Ok(Json(json!({"packs": packs})))
}

pub(crate) fn active_engine_name(app: &Server, is_public: bool) -> Result<Option<String>> {
    let names = runnable_engines(app)?;
    if names.is_empty() {
        return Ok(None);
    }
    let selected = if is_public { None } else { app.studio_engine.read().ok().and_then(|guard| guard.clone()) };
    let preferred = selected.as_deref().or(app.config.default_engine.as_deref());
    if let Some(configured) = preferred
        && names.iter().any(|name| name == configured)
    {
        return Ok(Some(configured.to_owned()));
    }
    if names.iter().any(|name| name == "bof3-enhanced") {
        return Ok(Some("bof3-enhanced".to_owned()));
    }
    Ok(names.first().cloned())
}

pub(crate) async fn engines(State(app): State<App>, public: Option<Extension<PublicOrigin>>) -> Result<Json<Value>> {
    let is_public = public.is_some();
    let names = runnable_engines(&app)?;
    let default = active_engine_name(&app, is_public)?;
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
        "engines": names.as_ref(),
        "default": default,
        "latest": latest,
        "entries": entries,
    })))
}

#[derive(Clone)]
pub(crate) struct Compressible;

// Identifying an open file revision must never require reading the video before a seek.
fn file_tag(file: &File) -> Result<ETag> {
    let meta = file.metadata().map_err(status)?;
    let modified = meta.modified().map_err(status)?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        format!("{:x}-{:x}-{:x}-{:x}", meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let id = meta.created().ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok()).unwrap_or_default().as_nanos();
    Ok(format!(r#""{id}-{modified:x}-{:x}""#, meta.len()).parse().expect("file revision"))
}

// Strong validators identify the selected representation, including its content coding.
pub(crate) async fn revalidate(request: Request, next: Next) -> Response {
    let condition = request.headers().typed_get::<IfNoneMatch>();
    let mut response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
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

pub(crate) fn static_file(root: Option<&Dir>, path: &str, mut headers: HeaderMap, private: bool) -> Result<Response> {
    let file = open(root.ok_or(StatusCode::NOT_FOUND)?, path)?;
    let tag = file_tag(&file)?;
    let range = headers.contains_key(header::RANGE);
    if headers.contains_key(header::IF_RANGE) && headers.typed_get::<IfRange>().is_none_or(|value| value.is_modified(Some(&tag), None)) {
        headers.remove(header::RANGE);
    }
    let mut response = serve_file(file, &headers)?;
    // Never attach ETag, immutable cache headers, or Compressible marker to non-2xx responses (e.g. 416).
    if !response.status().is_success() {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return Ok(response);
    }
    let ext = path.rsplit_once('.').map_or("", |(_, suffix)| suffix).to_ascii_lowercase();
    let immutable = path.starts_with("assets/") || path.contains("/assets/");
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
    let content_type = match ext.as_str() {
        "wgsl" => HeaderValue::from_static("text/wgsl; charset=utf-8"),
        _ => HeaderValue::from_str(mime_guess::from_path(path).first_or_octet_stream().as_ref()).unwrap(),
    };
    out.insert(header::CONTENT_TYPE, content_type);
    if !range && matches!(ext.as_str(), "html" | "js" | "css" | "json" | "svg" | "wasm" | "wgsl") {
        response.extensions_mut().insert(Compressible);
    }
    Ok(response)
}

pub(crate) async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

pub(crate) async fn engine(State(app): State<App>, public: Option<Extension<PublicOrigin>>, Path(path): Path<String>, uri: Uri, headers: HeaderMap) -> Result<Response> {
    let is_public = public.is_some();
    let has_trailing_slash = path.ends_with('/');
    let trimmed = path.trim_end_matches('/').to_owned();
    let query = uri.query().map(str::to_owned);
    blocking(move || {
        let root = app.engines.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        relative(&trimmed)?;
        let fs_path = if (trimmed == "latest" || trimmed.starts_with("latest/")) && root.metadata("latest").is_err() {
            let default = active_engine_name(&app, is_public)?.ok_or(StatusCode::NOT_FOUND)?;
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

#[derive(Clone, Debug)]
struct CachedZipEntry {
    name: String,
    index: usize,
    size: u64,
    stored: bool,
    data_start: Option<u64>,
    safe: bool,
}

struct CachedZip {
    len: u64,
    modified_nanos: u128,
    file: Arc<File>,
    entries: Vec<CachedZipEntry>,
    by_name: HashMap<String, usize>,
}

/// Thread-safe cache of parsed ZIP central directories and immutable file handles keyed by pack identity.
/// Eliminates repeated central-directory parsing and `openat` calls on VFS/mod reads.
#[derive(Default)]
pub(crate) struct ZipIndexCache {
    packs: RwLock<HashMap<String, Arc<CachedZip>>>,
}

impl ZipIndexCache {
    fn get_or_load(&self, cache_key: &str, root: &Dir, name: &str) -> Result<Arc<CachedZip>> {
        let meta = root.symlink_metadata(name).map_err(status)?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(StatusCode::FORBIDDEN);
        }
        if !kind.is_file() {
            return Err(StatusCode::NOT_FOUND);
        }
        let len = meta.len();
        let modified_nanos = meta.modified().map_err(status)?.into_std().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();

        if let Ok(guard) = self.packs.read()
            && let Some(cached) = guard.get(cache_key)
            && cached.len == len
            && cached.modified_nanos == modified_nanos
        {
            return Ok(Arc::clone(cached));
        }

        let file = open(root, name)?;
        let mut zip = ZipArchive::new(BufReader::new(&file)).map_err(zip_status)?;
        let mut entries = Vec::with_capacity(zip.len());
        let mut by_name = HashMap::with_capacity(zip.len());
        for index in 0..zip.len() {
            let item = zip.by_index_raw(index).map_err(zip_status)?;
            let entry_name = item.name().map_err(zip_status)?.into_owned();
            let is_file = item.is_file();
            let enclosed = item.enclosed_name().is_some();
            let safe = is_file && enclosed && relative(&entry_name).is_ok();
            let stored = item.compression() == zip::CompressionMethod::Stored;
            let data_start = if stored && safe { item.data_start() } else { None };
            let size = item.size();
            drop(item);
            let slot = entries.len();
            by_name.insert(entry_name.clone(), slot);
            entries.push(CachedZipEntry { name: entry_name, index, size, stored, data_start, safe });
        }
        drop(zip);
        let cached = Arc::new(CachedZip { len, modified_nanos, file: Arc::new(file), entries, by_name });
        if let Ok(mut guard) = self.packs.write() {
            guard.insert(cache_key.to_owned(), Arc::clone(&cached));
        }
        Ok(cached)
    }
}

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

fn index_zip(cache: &ZipIndexCache, namespace: &str, root: &Dir, pack: &str, files: &mut Vec<Entry>) -> Result<()> {
    let key = format!("{namespace}:{pack}");
    let cached = cache.get_or_load(&key, root, pack)?;
    for item in &cached.entries {
        if item.safe {
            files.push(Entry { path: format!("{pack}/{}", item.name), size: item.size });
        }
    }
    Ok(())
}

fn vfs_source(app: &Server) -> Option<(&'static str, &Dir, bool)> {
    app.vfs.as_ref().map(|root| ("vfs", root, true)).or_else(|| app.mods.as_ref().map(|root| ("mods", root, false)))
}

fn index_root(cache: &ZipIndexCache, namespace: &str, root: &Dir, allow_root_files: bool, files: &mut Vec<Entry>) -> Result<()> {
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
                index_zip(cache, namespace, root, &name, files)?;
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
        if let Some((ns, root, allow_root_files)) = vfs_source(&app) {
            index_root(&app.zip_cache, ns, root, allow_root_files, &mut files)?;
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

const INLINE_PREAD_MAX: u64 = 256 * 1024;
const PREAD_CHUNK_BYTES: usize = 64 * 1024;

fn pread_body(file: Arc<File>, start: u64, len: u64) -> Result<Body> {
    if len <= INLINE_PREAD_MAX {
        let mut buf = vec![0u8; len as usize];
        crate::disc::read_exact_at(&file, &mut buf, start).map_err(status)?;
        return Ok(Body::from(Bytes::from(buf)));
    }
    let end = start.checked_add(len).ok_or(StatusCode::RANGE_NOT_SATISFIABLE)?;
    let chunks = stream::try_unfold(start, move |offset| {
        let file = Arc::clone(&file);
        async move {
            if offset >= end {
                return Ok::<_, io::Error>(None);
            }
            let take = (end - offset).min(PREAD_CHUNK_BYTES as u64) as usize;
            let bytes = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0u8; take];
                crate::disc::read_exact_at(&file, &mut buf, offset)?;
                Ok::<_, io::Error>(Bytes::from(buf))
            })
            .await??;
            Ok(Some((bytes, offset + take as u64)))
        }
    });
    Ok(Body::from_stream(chunks))
}

struct ServeSource<'a> {
    cache: &'a ZipIndexCache,
    namespace: &'a str,
    root: &'a Dir,
    allow_root_files: bool,
}

fn serve_pack_entry(source: &ServeSource<'_>, pack: &str, path: &str, headers: &HeaderMap) -> Result<Response> {
    component(pack)?;
    relative(path)?;
    if !archive(pack) {
        let kind = source.root.symlink_metadata(pack).map_err(status)?.file_type();
        if kind.is_symlink() {
            return Err(StatusCode::FORBIDDEN);
        }
        if kind.is_dir() {
            let file = open(&source.root.open_dir(pack).map_err(status)?, path)?;
            return serve_file(file, headers);
        }
        return Err(StatusCode::NOT_FOUND);
    }

    let key = format!("{}:{pack}", source.namespace);
    let cached = source.cache.get_or_load(&key, source.root, pack)?;
    let Some(&slot) = cached.by_name.get(path) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let entry = &cached.entries[slot];
    if !entry.safe || entry.name != path {
        return Err(StatusCode::FORBIDDEN);
    }
    let size = entry.size;
    // Fast-path for Stored ZIP entries: positional pread over cached Arc<File> with zero openat.
    if entry.stored
        && let Some(data_start) = entry.data_start
    {
        let file = Arc::clone(&cached.file);
        return transfer(headers, size, move |offset, len| {
            let start = data_start.checked_add(offset).ok_or(StatusCode::RANGE_NOT_SATISFIABLE)?;
            pread_body(file, start, len)
        });
    }

    let index = entry.index;
    let stored = entry.stored;
    let zip = open_zip(source.root, pack)?;
    transfer(headers, size, move |offset, len| Ok(stream_entry(zip, index, stored, offset, len)))
}

fn serve_entry(source: &ServeSource<'_>, path: &str, headers: &HeaderMap) -> Result<Response> {
    relative(path)?;
    let Some((head, tail)) = path.split_once('/') else {
        if !source.allow_root_files {
            return Err(StatusCode::NOT_FOUND);
        }
        let kind = source.root.symlink_metadata(path).map_err(status)?.file_type();
        if kind.is_symlink() {
            return Err(StatusCode::FORBIDDEN);
        }
        if !kind.is_file() || archive(path) {
            return Err(StatusCode::NOT_FOUND);
        }
        return serve_file(open(source.root, path)?, headers);
    };
    serve_pack_entry(source, head, tail, headers)
}

pub(crate) async fn asset(State(app): State<App>, Path((pack, path)): Path<(String, String)>, headers: HeaderMap) -> Result<Response> {
    component(&pack)?;
    relative(&path)?;
    blocking(move || {
        let root = app.mods.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let source = ServeSource { cache: &app.zip_cache, namespace: "mods", root, allow_root_files: false };
        serve_pack_entry(&source, &pack, &path, &headers)
    })
    .await
}

pub(crate) async fn vfs_entry(State(app): State<App>, Path(path): Path<String>, headers: HeaderMap) -> Result<Response> {
    relative(&path)?;
    blocking(move || {
        let (namespace, root, allow_root_files) = vfs_source(&app).ok_or(StatusCode::NOT_FOUND)?;
        let source = ServeSource { cache: &app.zip_cache, namespace, root, allow_root_files };
        serve_entry(&source, &path, &headers)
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

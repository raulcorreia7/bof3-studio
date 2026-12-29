use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use cap_std::fs::Dir;
use futures_util::stream;
use headers::{AcceptRanges, ContentLength, ContentRange, ContentType, HeaderMapExt};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;
use zip::{ZipArchive, result::ZipError};

use crate::{App, Result, Server, blocking, component, file_response, open, relative, status};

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

pub(crate) async fn engines(State(app): State<App>) -> Result<Json<Value>> {
    let engines = blocking(move || listing(app.engines.as_ref(), false)).await?;
    Ok(Json(json!({"engines": engines})))
}

fn static_file(root: Option<&Dir>, path: &str) -> Result<Response> {
    let root = root.ok_or(StatusCode::NOT_FOUND)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    file_response(open(root, path)?, mime.as_ref())
}

pub(crate) async fn engine(State(app): State<App>, Path(path): Path<String>) -> Result<Response> {
    blocking(move || static_file(app.engines.as_ref(), &path)).await
}

pub(crate) async fn index(State(app): State<App>) -> Result<Response> {
    blocking(move || static_file(app.previews.as_ref(), "index.html")).await
}

pub(crate) async fn preview(State(app): State<App>, Path(path): Path<String>) -> Result<Response> {
    blocking(move || static_file(app.previews.as_ref(), &path)).await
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
    Body::from_stream(stream::unfold(receiver, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }))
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

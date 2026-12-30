use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{TryStreamExt, stream};
use headers::{AcceptRanges, ContentLength, ContentRange, ETag, HeaderMapExt, IfMatch, IfNoneMatch, IfRange};
use http_range_header::parse_range_header_with_max_ranges;
use uuid::Uuid;

use crate::{App, Result};

const BLOCK: u64 = 64 * 1024;

pub(crate) struct Disc {
    pub(crate) len: u64,
    modified: SystemTime,
    tag: ETag,
    reader: Mutex<Reader>,
}

struct Reader {
    file: File,
    blocks: lru::LruCache<u64, Bytes>,
}

impl Disc {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(io::Error::other("expected a nonempty disc image"));
        }

        // A mount owns one immutable file handle. Remounts always invalidate partial responses,
        // even for same-size replacements, without scanning the disc at startup.
        let tag = format!("\"{}\"", Uuid::new_v4()).parse().expect("quoted UUID");
        let blocks = lru::LruCache::new(NonZeroUsize::new(128).unwrap());
        Ok(Self { len: metadata.len(), modified: metadata.modified()?, tag, reader: Mutex::new(Reader { file, blocks }) })
    }

    fn reader(&self) -> io::Result<std::sync::MutexGuard<'_, Reader>> {
        let reader = self.reader.lock().map_err(|_| io::Error::other("disc reader unavailable"))?;
        let metadata = reader.file.metadata()?;
        if metadata.len() != self.len || metadata.modified()? != self.modified {
            return Err(io::Error::other("mounted image changed"));
        }
        Ok(reader)
    }

    fn read(&self, reader: &mut Reader, offset: u64, end: u64) -> io::Result<Bytes> {
        let base = offset / BLOCK * BLOCK;
        let block = match reader.blocks.get(&base) {
            Some(data) => data.clone(),
            None => {
                let mut data = vec![0; (self.len - base).min(BLOCK) as usize];
                reader.file.seek(SeekFrom::Start(base))?;
                reader.file.read_exact(&mut data)?;
                let data = Bytes::from(data);
                reader.blocks.put(base, data.clone());
                data
            }
        };
        Ok(block.slice((offset - base) as usize..(end - base).min(BLOCK) as usize))
    }

    fn body(self: Arc<Self>, range: RangeInclusive<u64>) -> Body {
        let end = range.end() + 1;
        let batches = stream::try_unfold(*range.start(), move |mut offset| {
            let disc = self.clone();
            async move {
                if offset == end {
                    return Ok::<_, io::Error>(None);
                }
                // One blocking task per bounded batch. Each chunk remains a slice of a cache
                // block and the next batch waits for downstream demand.
                tokio::task::spawn_blocking(move || {
                    let mut reader = disc.reader()?;
                    let mut chunks = Vec::with_capacity(8);
                    while offset < end && chunks.len() < 8 {
                        let bytes = disc.read(&mut reader, offset, end)?;
                        offset += bytes.len() as u64;
                        chunks.push(Ok::<_, io::Error>(bytes));
                    }
                    Ok(Some((stream::iter(chunks), offset)))
                })
                .await?
            }
        });
        Body::from_stream(batches.try_flatten())
    }
}

pub(crate) fn single_range(headers: &HeaderMap, len: u64) -> Option<RangeInclusive<u64>> {
    if len == 0 {
        return None;
    }
    let mut values = headers.get_all(header::RANGE).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    parse_range_header_with_max_ranges(value, NonZeroUsize::MIN).ok()?.validate(len).ok()?.pop()
}

async fn mounted(app: &App) -> Result<Arc<Disc>> {
    let disc = app.disc.clone().ok_or(StatusCode::NOT_FOUND)?;
    crate::blocking(move || {
        drop(disc.reader().map_err(|_| StatusCode::CONFLICT)?);
        Ok(disc)
    })
    .await
}

pub(crate) async fn info(State(app): State<App>) -> Result<axum::Json<serde_json::Value>> {
    let disc = mounted(&app).await?;
    let mut headers = HeaderMap::new();
    headers.typed_insert(disc.tag.clone());
    Ok(axum::Json(serde_json::json!({
        "total_bytes": disc.len,
        "sector_size": app.config.sector_size.map_or(2352, u32::from),
        "etag": headers[header::ETAG].to_str().expect("quoted UUID"),
        "serial": app.config.serial.as_deref().unwrap_or_default(),
        "cue_text": app.config.cue_text.as_deref().unwrap_or_default()
    })))
}

pub(crate) async fn range(State(app): State<App>, method: Method, headers: HeaderMap) -> Result<Response> {
    let disc = mounted(&app).await?;
    let mut out = HeaderMap::new();
    out.typed_insert(AcceptRanges::bytes());
    out.typed_insert(disc.tag.clone());
    if headers.contains_key(header::IF_MATCH) && !headers.typed_get::<IfMatch>().is_some_and(|condition| condition.precondition_passes(&disc.tag)) {
        return Ok((StatusCode::PRECONDITION_FAILED, out).into_response());
    }
    if headers.typed_get::<IfNoneMatch>().is_some_and(|condition| !condition.precondition_passes(&disc.tag)) {
        return Ok((StatusCode::NOT_MODIFIED, out).into_response());
    }
    if method == Method::HEAD {
        out.typed_insert(ContentLength(disc.len));
        return Ok(out.into_response());
    }
    // Never fall back to a full image transfer on a missing or stale range.
    if headers.contains_key(header::IF_RANGE) && headers.typed_get::<IfRange>().is_none_or(|condition| condition.is_modified(Some(&disc.tag), None)) {
        return Ok((StatusCode::PRECONDITION_FAILED, out).into_response());
    }
    let Some(range) = single_range(&headers, disc.len) else {
        out.typed_insert(ContentRange::unsatisfied_bytes(disc.len));
        return Ok((StatusCode::RANGE_NOT_SATISFIABLE, out).into_response());
    };

    out.typed_insert(ContentLength(range.end() - range.start() + 1));
    out.typed_insert(ContentRange::bytes(range.clone(), disc.len).expect("validated byte range"));
    out.typed_insert(headers::ContentType::octet_stream());
    Ok((StatusCode::PARTIAL_CONTENT, out, disc.body(range)).into_response())
}

mod assets;
mod disc;
mod slices;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cap_std::fs::Dir;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;
use tower_http::compression::{CompressionLayer, CompressionLevel};

#[derive(Default)]
pub struct Config {
    pub disc: Option<PathBuf>,
    pub sector_size: Option<std::num::NonZeroU32>,
    pub serial: Option<String>,
    pub cue_text: Option<String>,
    pub slices_dir: Option<PathBuf>,
    pub mods_dir: Option<PathBuf>,
    pub vfs_dir: Option<PathBuf>,
    pub previews_dir: Option<PathBuf>,
    pub private_dir: Option<PathBuf>,
    pub engine_dir: Option<PathBuf>,
    pub engine_bin: Option<PathBuf>,
}

struct Server {
    config: Config,
    disc: Option<Arc<disc::Disc>>,
    slices: Option<Dir>,
    mods: Option<Dir>,
    vfs: Option<Dir>,
    previews: Option<Dir>,
    private: Option<Dir>,
    engines: Option<Dir>,
    capture: Semaphore,
}

type App = Arc<Server>;
type Result<T> = std::result::Result<T, StatusCode>;

pub fn router(config: Config) -> io::Result<Router> {
    let directory = |path: &Path| Dir::open_ambient_dir(path, cap_std::ambient_authority());
    let app = Server {
        disc: config.disc.as_deref().map(disc::Disc::open).transpose()?.map(Arc::new),
        slices: config.slices_dir.as_deref().map(directory).transpose()?,
        mods: config.mods_dir.as_deref().map(directory).transpose()?,
        vfs: config.vfs_dir.as_deref().map(directory).transpose()?,
        previews: config.previews_dir.as_deref().map(directory).transpose()?,
        private: config.private_dir.as_deref().map(directory).transpose()?,
        engines: config.engine_dir.as_deref().map(directory).transpose()?,
        capture: Semaphore::new(1),
        config,
    };

    // Content-Range describes the original asset bytes. Only entire VFS bodies negotiate coding.
    let compression = CompressionLayer::new().quality(CompressionLevel::Fastest).compress_when(|status: StatusCode, _, _: &axum::http::HeaderMap, _: &axum::http::Extensions| status == StatusCode::OK);
    let vfs = Router::new().route("/vfs/index", get(assets::index_files)).route("/vfs/file/{*path}", get(assets::vfs_entry)).route("/vfs/{*path}", get(assets::vfs_entry)).layer(compression);

    let api = Router::new()
        .route("/health", get(health))
        .route("/disc/info", get(disc::info))
        .route("/disc/range", get(disc::range))
        .route("/disc/bin", get(disc::range))
        .route("/slices/{id}/manifest", get(slices::manifest))
        .route("/slices/{id}/state", get(slices::state))
        .merge(vfs)
        .route("/mods/list", get(assets::packs))
        .route("/mods/{pack}/{*path}", get(assets::asset))
        .route("/engines", get(assets::engines))
        .route("/capture", post(slices::capture));

    Ok(Router::new()
        .route("/engines/{*path}", get(assets::engine))
        .route("/", get(assets::index))
        .route("/bof3-previews/", get(assets::index))
        .route("/bof3-previews/private", get(assets::not_found))
        .route("/bof3-previews/private/", get(assets::not_found))
        .route("/bof3-previews/private/{*path}", get(assets::private_preview))
        .route("/bof3-previews/{*path}", get(assets::preview))
        .route("/{*path}", get(assets::preview))
        .layer(
            CompressionLayer::new()
                .quality(CompressionLevel::Fastest)
                .compress_when(|status: StatusCode, _, _: &axum::http::HeaderMap, ext: &axum::http::Extensions| status == StatusCode::OK && ext.get::<assets::Compressible>().is_some()),
        )
        .layer(middleware::from_fn(assets::revalidate))
        .nest("/api/v1", api)
        .layer(middleware::from_fn(isolate))
        .with_state(Arc::new(app)))
}

async fn health(State(app): State<App>) -> Json<Value> {
    Json(json!({"ok": true, "disc": app.disc.is_some(), "capture": app.config.engine_bin.is_some()}))
}

async fn isolate(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    headers.insert("cross-origin-embedder-policy", HeaderValue::from_static("require-corp"));
    headers.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

async fn blocking<T: Send + 'static>(task: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(task).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

fn status(error: io::Error) -> StatusCode {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => StatusCode::NOT_FOUND,
        io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn component(name: &str) -> Result<()> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\', ':', '\0']) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

fn relative(path: &str) -> Result<()> {
    path.split('/').try_for_each(component)
}

fn open(root: &Dir, path: &str) -> Result<File> {
    relative(path)?;
    if !root.metadata(path).map_err(status)?.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(root.open(path).map_err(status)?.into_std())
}

fn file_response(file: File, mime: &str) -> Result<Response> {
    let len = file.metadata().map_err(status)?.len();
    let body = Body::from_stream(ReaderStream::with_capacity(tokio::fs::File::from_std(file), 65536));
    Ok(([(header::CONTENT_TYPE, mime), (header::CONTENT_LENGTH, &len.to_string())], body).into_response())
}

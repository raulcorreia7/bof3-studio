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
use bof3_studio_core::api::{StudioState, routes as studio_routes};
use bof3_studio_core::http::studio_api_router;
use bof3_studio_core::workspace::Workspace;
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
    pub default_engine: Option<String>,
    pub engine_bin: Option<PathBuf>,
    pub workspace_dir: Option<PathBuf>,
    pub disc_dir: Option<PathBuf>,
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
    studio: Option<Arc<StudioState>>,
    capture: Semaphore,
}

type App = Arc<Server>;
type Result<T> = std::result::Result<T, StatusCode>;

pub fn router(config: Config) -> io::Result<Router> {
    let directory = |path: &Path| Dir::open_ambient_dir(path, cap_std::ambient_authority());
    let studio = match config.workspace_dir.as_deref() {
        Some(dir) => {
            let ws = Workspace::open_or_create(dir).map_err(io::Error::other)?;
            Some(Arc::new(StudioState::from_workspace_with_options(ws, String::new(), None, config.disc_dir.clone(), config.previews_dir.clone())))
        }
        None => None,
    };
    let app = Server {
        disc: config.disc.as_deref().map(disc::Disc::open).transpose()?.map(Arc::new),
        slices: config.slices_dir.as_deref().map(directory).transpose()?,
        mods: config.mods_dir.as_deref().map(directory).transpose()?,
        vfs: config.vfs_dir.as_deref().map(directory).transpose()?,
        previews: config.previews_dir.as_deref().map(directory).transpose()?,
        private: config.private_dir.as_deref().map(directory).transpose()?,
        engines: config.engine_dir.as_deref().map(directory).transpose()?,
        studio: studio.clone(),
        capture: Semaphore::new(1),
        config,
    };
    let app_arc = Arc::new(app);

    // Content-Range describes the original asset bytes. Only entire VFS bodies negotiate coding.
    let compression = CompressionLayer::new().quality(CompressionLevel::Fastest).compress_when(|status: StatusCode, _, _: &axum::http::HeaderMap, _: &axum::http::Extensions| status == StatusCode::OK);
    let vfs = Router::new().route("/vfs/index", get(assets::index_files)).route("/vfs/file/{*path}", get(assets::vfs_entry)).route("/vfs/{*path}", get(assets::vfs_entry)).layer(compression);

    let mut api = Router::new()
        .route("/health", get(health))
        .route("/capabilities", get(capabilities))
        .route("/disc/info", get(disc::info))
        .route("/disc/range", get(disc::range))
        .route("/disc/bin", get(disc::range))
        .route("/slices/{id}/manifest", get(slices::manifest))
        .route("/slices/{id}/state", get(slices::state))
        .merge(vfs)
        .route("/mods/list", get(assets::packs))
        .route("/mods/{pack}/{*path}", get(assets::asset))
        .route("/engines", get(assets::engines))
        .route("/capture", post(slices::capture))
        .with_state(Arc::clone(&app_arc));

    if let Some(studio_state) = studio {
        api = api.nest("/studio", studio_api_router(studio_state));
    }

    Ok(Router::new()
        .route("/health", get(health))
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
        .with_state(app_arc)
        .nest("/api/v1", api)
        .layer(middleware::from_fn(isolate)))
}

async fn health(State(app): State<App>) -> Result<Json<Value>> {
    let default_engine = blocking({
        let app = Arc::clone(&app);
        move || assets::default_engine_name(&app)
    })
    .await?;
    let engine_url = default_engine.as_ref().map(|_| "/engines/latest/");
    Ok(Json(json!({
        "ok": true,
        "disc": app.disc.is_some(),
        "capture": app.config.engine_bin.is_some(),
        "studio": app.studio.is_some(),
        "default_engine": default_engine,
        "engine_url": engine_url,
    })))
}

async fn capabilities(State(app): State<App>) -> Json<Value> {
    if let Some(studio) = app.studio.as_deref() {
        let mut payload = studio_routes::capabilities_payload(studio);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("disc_attached".into(), json!(app.disc.is_some() || app.config.disc_dir.is_some()));
            obj.insert("static_ui".into(), json!(app.previews.is_some()));
        }
        Json(payload)
    } else {
        Json(json!({
            "schema": 1,
            "studio": false,
            "workspaces": [],
            "disc_attached": app.disc.is_some(),
            "static_ui": app.previews.is_some(),
            "binary_ws": false,
            "sse_events": false
        }))
    }
}

fn is_trustworthy_origin(request: &Request) -> bool {
    if request.uri().scheme_str().is_some_and(|scheme| scheme.eq_ignore_ascii_case("https")) {
        return true;
    }
    if request.headers().get("x-forwarded-proto").and_then(|value| value.to_str().ok()).and_then(|value| value.split(',').next()).is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https")) {
        return true;
    }
    if request.headers().get(header::FORWARDED).and_then(|value| value.to_str().ok()).is_some_and(|value| {
        value.split(',').flat_map(|entry| entry.split(';')).any(|pair| {
            let Some((key, val)) = pair.split_once('=') else {
                return false;
            };
            key.trim().eq_ignore_ascii_case("proto") && val.trim().trim_matches('"').eq_ignore_ascii_case("https")
        })
    }) {
        return true;
    }
    let Some(raw_host) = request.headers().get(header::HOST).and_then(|value| value.to_str().ok()).or_else(|| request.uri().host()) else {
        return true;
    };
    let host = if let Some(rest) = raw_host.trim().strip_prefix('[') { rest.split(']').next().unwrap_or("") } else { raw_host.trim().split(':').next().unwrap_or("") };
    let lower = host.trim().to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost") || lower == "::1" || lower.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

async fn isolate(request: Request, next: Next) -> Response {
    let trustworthy = is_trustworthy_origin(&request);
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if trustworthy {
        headers.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
        headers.insert("cross-origin-embedder-policy", HeaderValue::from_static("require-corp"));
        headers.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
    } else {
        headers.insert("cross-origin-resource-policy", HeaderValue::from_static("cross-origin"));
    }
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

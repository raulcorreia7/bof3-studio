mod assets;
mod disc;
mod meta;
mod modpacks;
mod mods;
mod remaster;
mod slices;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bof3_studio_core::api::{StudioState, routes as studio_routes};
use bof3_studio_core::http::studio_api_router;
use bof3_studio_core::workspace::Workspace;
use bof3_studio_schema::{CapabilitiesResponse, HealthResponse};
use cap_std::fs::Dir;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;
use tower_http::compression::{CompressionLayer, CompressionLevel};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CoopCoepMode {
    #[default]
    Auto,
    On,
    Off,
}

impl std::str::FromStr for CoopCoepMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "on" | "true" | "1" | "always" => Ok(Self::On),
            "off" | "false" | "0" | "never" => Ok(Self::Off),
            other => Err(format!("invalid COOP/COEP mode {other:?}; expected auto, on, or off")),
        }
    }
}

#[derive(Default)]
pub struct Config {
    pub data_dir: Option<PathBuf>,
    pub disc: Option<PathBuf>,
    pub sector_size: Option<std::num::NonZeroU32>,
    pub serial: Option<String>,
    pub cue_text: Option<String>,
    pub slices_dir: Option<PathBuf>,
    pub mods_dir: Option<PathBuf>,
    pub saves_dir: Option<PathBuf>,
    pub vfs_dir: Option<PathBuf>,
    pub previews_dir: Option<PathBuf>,
    pub private_dir: Option<PathBuf>,
    pub engine_dir: Option<PathBuf>,
    pub default_engine: Option<String>,
    pub engine_bin: Option<PathBuf>,
    pub workspace_dir: Option<PathBuf>,
    pub disc_dir: Option<PathBuf>,
    pub public_url: Option<String>,
    pub site_name: Option<String>,
    pub cors_origins: Vec<String>,
    pub coop_coep: CoopCoepMode,
    pub cache_mb: Option<usize>,
    pub read_only: bool,
    pub auth_token: Option<String>,
    pub mod_catalog_url: Option<String>,
    pub remaster_work: Option<PathBuf>,
    pub remaster_out: Option<PathBuf>,
    pub modpacks_dir: Option<PathBuf>,
}

impl Config {
    /// Auto-discovers standard subdirectories under `data_dir` without overwriting explicit flags.
    pub fn resolve_data_dir(&mut self) -> io::Result<()> {
        let Some(root) = self.data_dir.clone() else {
            return Ok(());
        };
        if !root.is_dir() {
            return Ok(());
        }
        let disc_sub = root.join("disc");
        if disc_sub.is_dir() {
            if self.disc_dir.is_none() {
                self.disc_dir = Some(disc_sub.clone());
            }
            let mut files: Vec<PathBuf> = std::fs::read_dir(&disc_sub)?.filter_map(|e| e.ok().map(|entry| entry.path())).filter(|p| p.is_file()).collect();
            files.sort();
            if self.disc.is_none() {
                self.disc = files.iter().find(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "bin" | "img" | "iso"))).cloned();
            }
            if self.cue_text.is_none()
                && let Some(cue) = files.iter().find(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("cue")))
            {
                self.cue_text = Some(std::fs::read_to_string(cue)?);
            }
        }
        for (sub, target) in [
            ("mods", &mut self.mods_dir),
            ("saves", &mut self.saves_dir),
            ("vfs", &mut self.vfs_dir),
            ("slices", &mut self.slices_dir),
            ("projects", &mut self.workspace_dir),
            ("private", &mut self.private_dir),
            ("remaster/work", &mut self.remaster_work),
            ("remaster/out", &mut self.remaster_out),
            ("modpacks", &mut self.modpacks_dir),
        ] {
            let candidate = root.join(sub);
            if target.is_none() && candidate.is_dir() {
                *target = Some(candidate);
            }
        }
        Ok(())
    }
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
    has_remaster: bool,
    zip_cache: assets::ZipIndexCache,
    capture: Semaphore,
}

type App = Arc<Server>;
type Result<T> = std::result::Result<T, StatusCode>;

pub fn router(mut config: Config) -> io::Result<Router> {
    config.resolve_data_dir()?;
    let directory = |path: &Path| Dir::open_ambient_dir(path, cap_std::ambient_authority());
    let remaster_state = remaster::RemasterState::open(config.remaster_work.as_deref(), config.remaster_out.as_deref())?;
    let modpacks_state = modpacks::ModpacksState::open(config.modpacks_dir.as_deref())?;
    let studio = match config.workspace_dir.as_deref() {
        Some(dir) => {
            let ws = Workspace::open_or_create(dir).map_err(io::Error::other)?;
            Some(Arc::new(StudioState::from_workspace_with_options(ws, String::new(), None, config.disc_dir.clone(), config.previews_dir.clone())))
        }
        None => None,
    };
    let cache_mb = config.cache_mb.unwrap_or(disc::DEFAULT_CACHE_MB);
    let app = Server {
        disc: config.disc.as_deref().map(|p| disc::Disc::open_with_cache_mb(p, cache_mb)).transpose()?.map(Arc::new),
        slices: config.slices_dir.as_deref().map(directory).transpose()?,
        mods: config.mods_dir.as_deref().map(directory).transpose()?,
        vfs: config.vfs_dir.as_deref().map(directory).transpose()?,
        previews: config.previews_dir.as_deref().map(directory).transpose()?,
        private: config.private_dir.as_deref().map(directory).transpose()?,
        engines: config.engine_dir.as_deref().map(directory).transpose()?,
        studio: studio.clone(),
        has_remaster: remaster_state.is_some(),
        zip_cache: assets::ZipIndexCache::default(),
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
        .route("/mods/catalog", get(mods::catalog))
        .route("/mods/state", get(mods::get_state).post(mods::set_state))
        .route("/mods/install", post(mods::install))
        .route("/mods/{pack}/{*path}", get(assets::asset))
        .route("/engines", get(assets::engines))
        .route("/capture", post(slices::capture))
        .with_state(Arc::clone(&app_arc));

    if let Some(studio_state) = studio {
        api = api.nest("/studio", studio_api_router(studio_state));
    }
    if let Some(remaster_state) = remaster_state {
        api = api.nest("/remaster", remaster::router(remaster_state));
    }
    if let Some(ref mp_state) = modpacks_state {
        api = api.nest("/modpacks", modpacks::api_router(Arc::clone(mp_state)));
    }

    let api = api.layer(middleware::from_fn(api_no_store)).layer(middleware::from_fn_with_state(Arc::clone(&app_arc), api_guard));

    let mut root_router = Router::new()
        .route("/health", get(health))
        .route("/engines/{*path}", get(assets::engine))
        .route("/", get(assets::index))
        .route("/p/{slug}", get(meta::preview_entity))
        .route("/p/{slug}/", get(meta::preview_entity))
        .route("/studio", get(meta::studio_root))
        .route("/studio/", get(meta::studio_root))
        .route("/studio/{tab}", get(meta::studio_tab))
        .route("/studio/{tab}/", get(meta::studio_tab))
        .route("/play", get(meta::play_page))
        .route("/play/", get(meta::play_page))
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
        .with_state(Arc::clone(&app_arc))
        .nest("/api/v1", api);

    if let Some(mp_state) = modpacks_state {
        let guarded_posts = modpacks::root_post_router(Arc::clone(&mp_state)).layer(middleware::from_fn(api_no_store)).layer(middleware::from_fn_with_state(Arc::clone(&app_arc), api_guard));
        root_router = root_router.merge(modpacks::root_get_router(mp_state)).merge(guarded_posts);
    }

    Ok(root_router.layer(middleware::from_fn_with_state(app_arc, isolate)))
}

#[derive(serde::Serialize)]
struct ServerHealth {
    #[serde(flatten)]
    base: HealthResponse,
    slices: bool,
    mods: bool,
}

async fn health(State(app): State<App>) -> Result<Json<ServerHealth>> {
    let default_engine = blocking({
        let app = Arc::clone(&app);
        move || assets::default_engine_name(&app)
    })
    .await?;
    let engine_url = default_engine.as_ref().map(|_| "/engines/latest/".to_owned());
    Ok(Json(ServerHealth {
        base: HealthResponse { ok: true, disc: app.disc.is_some(), capture: app.config.engine_bin.is_some(), studio: app.studio.is_some(), default_engine, engine_url },
        slices: app.slices.is_some(),
        mods: app.mods.is_some(),
    }))
}

async fn capabilities(State(app): State<App>) -> Json<CapabilitiesResponse> {
    let mut payload = if let Some(studio) = app.studio.as_deref() {
        let mut p = studio_routes::capabilities_payload(studio);
        p.disc_attached = app.disc.is_some() || app.config.disc_dir.is_some();
        p.static_ui = app.previews.is_some();
        p
    } else {
        CapabilitiesResponse {
            schema: 1,
            studio: false,
            workspaces: Vec::new(),
            engine_backend: None,
            disc_attached: app.disc.is_some(),
            static_ui: app.previews.is_some(),
            binary_ws: false,
            sse_events: false,
        }
    };
    if app.has_remaster && !payload.workspaces.iter().any(|w| w == "pipeline") {
        payload.workspaces.push("pipeline".to_string());
    }
    Json(payload)
}

async fn api_no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().entry(header::CACHE_CONTROL).or_insert_with(|| HeaderValue::from_static("no-store"));
    response
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn origin_matches_host(origin: &str, host: &str) -> bool {
    let stripped = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://")).unwrap_or(origin);
    let authority = stripped.split('/').next().unwrap_or("");
    authority.eq_ignore_ascii_case(host.trim())
}

fn is_allowed_cors_origin(origin: &str, allowlist: &[String]) -> bool {
    allowlist.iter().any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(origin))
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "error": msg }))).into_response()
}

fn apply_cors(response: &mut Response, origin: Option<&str>, allowlist: &[String]) {
    if let Some(orig) = origin
        && is_allowed_cors_origin(orig, allowlist)
        && let Ok(val) = HeaderValue::from_str(orig)
    {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"));
        headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type, Authorization"));
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
}

async fn api_guard(State(app): State<App>, request: Request, next: Next) -> Response {
    let origin = request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_owned);
    if request.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins);
        return resp;
    }

    let is_mutating = !matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if is_mutating {
        // 1) Defense-in-depth read-only mode (e.g. public previews deployment).
        if app.config.read_only {
            let mut resp = json_error(StatusCode::FORBIDDEN, "server is running in read-only mode");
            apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins);
            return resp;
        }

        // 2) Optional bearer token authentication.
        let mut bearer_authed = false;
        if let Some(expected) = app.config.auth_token.as_deref().filter(|t| !t.is_empty()) {
            let provided = request.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
            match provided {
                Some(tok) if ct_eq(tok.as_bytes(), expected.as_bytes()) => {
                    bearer_authed = true;
                }
                _ => {
                    let mut resp = json_error(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
                    apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins);
                    return resp;
                }
            }
        }

        // 3) CSRF guard: Sec-Fetch-Site, Origin vs Host/CORS allowlist, and Content-Type.
        if !bearer_authed {
            let cors_ok = origin.as_deref().is_some_and(|orig| is_allowed_cors_origin(orig, &app.config.cors_origins));
            if let Some(sfs) = request.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok())
                && sfs.eq_ignore_ascii_case("cross-site")
                && !cors_ok
            {
                return json_error(StatusCode::FORBIDDEN, "cross-site mutating request blocked");
            }
            if let Some(orig) = origin.as_deref() {
                let host_ok = request.headers().get(header::HOST).and_then(|v| v.to_str().ok()).is_some_and(|h| origin_matches_host(orig, h));
                if !host_ok && !cors_ok {
                    return json_error(StatusCode::FORBIDDEN, "origin mismatch on mutating request");
                }
            }
            if let Some(ct) = request.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
                let lower = ct.trim().to_ascii_lowercase();
                if lower.starts_with("application/x-www-form-urlencoded") || lower.starts_with("text/html") {
                    return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported content-type for mutating API request");
                }
            }
        }
    }

    let mut response = next.run(request).await;
    apply_cors(&mut response, origin.as_deref(), &app.config.cors_origins);
    response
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

async fn isolate(State(app): State<App>, request: Request, next: Next) -> Response {
    let emit_coop_coep = match app.config.coop_coep {
        CoopCoepMode::On => true,
        CoopCoepMode::Off => false,
        CoopCoepMode::Auto => is_trustworthy_origin(&request),
    };
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if emit_coop_coep {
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

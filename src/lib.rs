// SPDX-License-Identifier: LicenseRef-MITNC-1.0
mod assets;
mod disc;
pub mod error;
mod meta;
mod modpacks;
mod mods;
mod preview;
mod remaster;
mod slices;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bof3_studio_core::api::{StudioState, routes as studio_routes};
use bof3_studio_core::engine_host::{EngineHost, Kind as EngineHostKind};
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
    type Err = error::Parse;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "on" | "true" | "1" | "always" => Ok(Self::On),
            "off" | "false" | "0" | "never" => Ok(Self::Off),
            other => Err(error::Parse::InvalidCoopCoepMode { value: other.to_owned() }),
        }
    }
}

pub enum EditorSource {
    Pack(PathBuf),
    Disc(PathBuf),
    Preview { disc: PathBuf, packs: Vec<PathBuf> },
}

pub struct NativeEditor {
    pub library: PathBuf,
    pub game_module: PathBuf,
    pub source: Option<EditorSource>,
}

impl NativeEditor {
    #[cfg(all(feature = "editor-ffi", unix))]
    fn connect(self) -> io::Result<Box<dyn EngineHost + Send>> {
        use bof3_studio_core::engine_host::{Dynamic, EditorHostConfigC};
        use std::ffi::CString;

        let canonical = |path: PathBuf, flag: &str| path.canonicalize().map_err(|e| io::Error::new(e.kind(), format!("cannot resolve {flag}: {e}")));
        let name = |path: PathBuf, flag: &str| -> io::Result<String> {
            canonical(path, flag)?.into_os_string().into_string().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{flag} must be UTF-8")))
        };
        let library = canonical(self.library, "--editor-host")?;
        let module = CString::new(name(self.game_module, "--game-module")?)?;
        let pack = match self.source {
            Some(EditorSource::Pack(path)) => Some(CString::new(name(path, "--editor-pack")?)?),
            Some(EditorSource::Disc(path)) => Some(CString::new(format!("disc:{}", name(path, "--editor-disc")?))?),
            Some(EditorSource::Preview { disc, packs }) => {
                let paths = packs.into_iter().map(|p| name(p, "--editor-pack")).collect::<io::Result<Vec<_>>>()?;
                let source = json!({ "disc": name(disc, "--editor-disc")?, "pack": paths });
                Some(CString::new(format!("preview:{source}"))?)
            }
            None => None,
        };
        // The FFI copies both strings before starting its session owner thread.
        let config = EditorHostConfigC { game_module_path: module.as_ptr(), pack_path: pack.as_deref().map_or(std::ptr::null(), std::ffi::CStr::as_ptr), ..EditorHostConfigC::headless(320, 180) };
        let host = Dynamic::load_with_config(&library, &config).map_err(io::Error::other)?;
        if !host.has_render_rgba() {
            return Err(io::Error::other("native editor host requires engine_editor_render_rgba"));
        }
        Ok(Box::new(host))
    }

    #[cfg(not(all(feature = "editor-ffi", unix)))]
    fn connect(self) -> io::Result<Box<dyn EngineHost + Send>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "native authoring requires a Unix build with --features editor-ffi"))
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
    pub native_editor: Option<NativeEditor>,
    pub workspace_dir: Option<PathBuf>,
    pub disc_dir: Option<PathBuf>,
    pub public_url: Option<String>,
    pub public_site_url: Option<String>,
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
    fn open_studio(&mut self) -> io::Result<Option<Arc<StudioState>>> {
        let Some(dir) = self.workspace_dir.as_deref() else {
            if self.native_editor.is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "native authoring requires --workspace DIR"));
            }
            return Ok(None);
        };
        let editor = match self.native_editor.take() {
            Some(editor) => Some(editor.connect()?),
            None => None,
        };
        let workspace = Workspace::open_or_create(dir).map_err(io::Error::other)?;
        let mut state = StudioState::from_workspace_with_options(workspace, String::new(), None, self.disc_dir.clone(), self.previews_dir.clone());
        if let Some(host) = editor {
            state.engine_host = std::sync::Mutex::new(host);
            state.engine_host_kind = EngineHostKind::DynamicFfi;
        }
        Ok(Some(Arc::new(state)))
    }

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
    studio_engine: RwLock<Option<String>>,
    engines_cache: RwLock<Option<assets::CachedEngines>>,
    studio: Option<Arc<StudioState>>,
    has_remaster: bool,
    zip_cache: assets::ZipIndexCache,
    capture: Semaphore,
}

type App = Arc<Server>;
type Result<T> = std::result::Result<T, StatusCode>;

#[derive(Clone, Copy)]
pub(crate) struct PublicOrigin;

pub struct DualRouters {
    pub studio: Router,
    pub public: Router,
}

struct OpenedServer {
    app: App,
    studio: Option<Arc<StudioState>>,
    remaster: Option<Arc<remaster::RemasterState>>,
    modpacks: Option<Arc<modpacks::ModpacksState>>,
}

const STUDIO_CORS_METHODS: &str = "GET, POST, PUT, PATCH, DELETE, OPTIONS";
const PUBLIC_ALLOW_METHODS: &str = "GET, HEAD, OPTIONS";

fn open_server(mut config: Config) -> io::Result<OpenedServer> {
    config.resolve_data_dir()?;
    let directory = |path: &Path| Dir::open_ambient_dir(path, cap_std::ambient_authority());
    let remaster = remaster::RemasterState::open(config.remaster_work.as_deref(), config.remaster_out.as_deref())?;
    let modpacks = modpacks::ModpacksState::open(config.modpacks_dir.as_deref())?;
    let studio = config.open_studio()?;
    let cache_mb = config.cache_mb.unwrap_or(disc::DEFAULT_CACHE_MB);
    let app = Arc::new(Server {
        disc: config.disc.as_deref().map(|p| disc::Disc::open_with_cache_mb(p, cache_mb)).transpose()?.map(Arc::new),
        slices: config.slices_dir.as_deref().map(directory).transpose()?,
        mods: config.mods_dir.as_deref().map(directory).transpose()?,
        vfs: config.vfs_dir.as_deref().map(directory).transpose()?,
        previews: config.previews_dir.as_deref().map(directory).transpose()?,
        private: config.private_dir.as_deref().map(directory).transpose()?,
        engines: config.engine_dir.as_deref().map(directory).transpose()?,
        studio_engine: RwLock::new(config.default_engine.clone()),
        engines_cache: RwLock::new(None),
        studio: studio.clone(),
        has_remaster: remaster.is_some(),
        zip_cache: assets::ZipIndexCache::default(),
        capture: Semaphore::new(1),
        config,
    });
    Ok(OpenedServer { app, studio, remaster, modpacks })
}

fn static_compression() -> CompressionLayer<impl tower_http::compression::Predicate> {
    CompressionLayer::new()
        .quality(CompressionLevel::Fastest)
        .compress_when(|status: StatusCode, _, _: &axum::http::HeaderMap, ext: &axum::http::Extensions| status == StatusCode::OK && ext.get::<assets::Compressible>().is_some())
}

fn build_studio_router(opened: OpenedServer) -> Router {
    let OpenedServer { app: app_arc, studio, remaster: remaster_state, modpacks: modpacks_state } = opened;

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
        .route("/studio/engine/views", get(preview::views))
        .route("/studio/engine/preview", post(preview::apply_preview))
        .route("/studio/engine/select", post(preview::select_engine))
        .route("/studio/engine/field", post(field_snapshot).layer(CompressionLayer::new().quality(CompressionLevel::Fastest)))
        .route("/studio/engine/field/mod", post(modpacks::field_mod))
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
        .layer(static_compression())
        .layer(middleware::from_fn(assets::revalidate))
        .with_state(Arc::clone(&app_arc))
        .nest("/api/v1", api);

    if let Some(mp_state) = modpacks_state {
        let guarded_posts = modpacks::root_post_router(Arc::clone(&mp_state)).layer(middleware::from_fn(api_no_store)).layer(middleware::from_fn_with_state(Arc::clone(&app_arc), api_guard));
        root_router = root_router.merge(modpacks::root_get_router(mp_state)).merge(guarded_posts);
    }

    root_router.layer(middleware::from_fn_with_state(app_arc, isolate))
}

/// Builds a strictly read-only public router exposing only previews and public WASM engines.
fn build_public_router(app: App) -> Router {
    let public_api = Router::new()
        .route("/health", get(public_health))
        .route("/capabilities", get(public_capabilities))
        .route("/engines", get(assets::engines))
        .with_state(Arc::clone(&app))
        .layer(middleware::from_fn(api_no_store))
        .layer(middleware::from_fn_with_state(Arc::clone(&app), public_api_guard));

    Router::new()
        .route("/health", get(public_health))
        .route("/engines/{*path}", get(assets::engine))
        .route("/", get(assets::index))
        .route("/p/{slug}", get(meta::preview_entity))
        .route("/p/{slug}/", get(meta::preview_entity))
        .route("/play", get(meta::play_page))
        .route("/play/", get(meta::play_page))
        .route("/bof3-previews/", get(assets::index))
        // Shadow blocked prefixes before catch-alls so static files in previews_dir cannot leak them.
        .route("/studio", get(assets::not_found))
        .route("/studio/", get(assets::not_found))
        .route("/studio/{*path}", get(assets::not_found))
        .route("/bof3-previews/studio", get(assets::not_found))
        .route("/bof3-previews/studio/", get(assets::not_found))
        .route("/bof3-previews/studio/{*path}", get(assets::not_found))
        .route("/bof3-previews/private", get(assets::not_found))
        .route("/bof3-previews/private/", get(assets::not_found))
        .route("/bof3-previews/private/{*path}", get(assets::not_found))
        .route("/mix", get(assets::not_found))
        .route("/mix/", get(assets::not_found))
        .route("/mix/{*path}", get(assets::not_found))
        .route("/preview/images.zip", get(assets::not_found))
        .route("/bof3-previews/{*path}", get(assets::preview))
        .route("/{*path}", get(assets::preview))
        .layer(static_compression())
        .layer(middleware::from_fn(assets::revalidate))
        .with_state(Arc::clone(&app))
        .nest("/api/v1", public_api)
        .layer(axum::Extension(PublicOrigin))
        .layer(middleware::from_fn(public_method_guard))
        .layer(middleware::from_fn_with_state(app, isolate))
}

pub fn router(config: Config) -> io::Result<Router> {
    open_server(config).map(build_studio_router)
}

/// Opens shared server state once and returns distinct private Studio and read-only public routers.
pub fn dual_routers(config: Config) -> io::Result<DualRouters> {
    let opened = open_server(config)?;
    let public = build_public_router(Arc::clone(&opened.app));
    let studio = build_studio_router(opened);
    Ok(DualRouters { studio, public })
}

#[derive(serde::Serialize)]
struct ServerHealth {
    #[serde(flatten)]
    base: HealthResponse,
    slices: bool,
    mods: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    native_editor: bool,
}

async fn health(State(app): State<App>) -> Result<Json<ServerHealth>> {
    let default_engine = assets::active_engine_name(&app, false)?;
    let engine_url = default_engine.as_ref().map(|_| "/engines/latest/".to_owned());
    Ok(Json(ServerHealth {
        base: HealthResponse { ok: true, disc: app.disc.is_some(), capture: app.config.engine_bin.is_some(), studio: app.studio.is_some(), default_engine, engine_url },
        slices: app.slices.is_some(),
        mods: app.mods.is_some(),
        native_editor: !app.config.read_only && app.studio.as_ref().is_some_and(|s| s.engine_host_kind == EngineHostKind::DynamicFfi),
    }))
}

async fn public_health(State(app): State<App>) -> Result<Response> {
    let default_engine = assets::active_engine_name(&app, true)?;
    let engine_url = default_engine.as_ref().map(|_| "/engines/latest/".to_owned());
    let payload = ServerHealth { base: HealthResponse { ok: true, disc: false, capture: false, studio: false, default_engine, engine_url }, slices: false, mods: false, native_editor: false };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(payload)).into_response())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct FieldSnapshot {
    area: u16,
    width: u16,
    height: u16,
    player: serde_json::Value,
    next: usize,
    cells: Vec<serde_json::Value>,
    models: Vec<serde_json::Value>,
}

// Hold the host across all pages so playback cannot change the scene halfway through a read.
// Routing each page through the generic console would also invalidate the frame cache per page.
async fn field_snapshot(State(app): State<App>) -> Result<Json<FieldSnapshot>> {
    blocking(move || {
        let studio = app.studio.as_ref().filter(|s| s.engine_host_kind == EngineHostKind::DynamicFfi).ok_or(StatusCode::CONFLICT)?;
        let mut host = studio.engine_host.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut fetch = |offset: usize| -> Result<FieldSnapshot> {
            let page = host.exec_command(&format!("field_info {offset}")).map_err(|_| StatusCode::CONFLICT)?;
            serde_json::from_str(&page).map_err(|_| StatusCode::BAD_GATEWAY)
        };
        let mut field = fetch(0)?;
        while field.next != 0 {
            if field.next != field.cells.len() + field.models.len() {
                return Err(StatusCode::BAD_GATEWAY);
            }
            let page = fetch(field.next)?;
            if (page.area, page.width, page.height) != (field.area, field.width, field.height) || (page.next != 0 && page.next <= field.next) {
                return Err(StatusCode::BAD_GATEWAY);
            }
            field.cells.extend(page.cells);
            field.models.extend(page.models);
            field.next = page.next;
        }
        if field.cells.len() != usize::from(field.width) * usize::from(field.height) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(Json(field))
    })
    .await
}

async fn capabilities(State(app): State<App>) -> Json<CapabilitiesResponse> {
    let mut payload = if let Some(studio) = app.studio.as_deref() {
        let mut p = studio_routes::capabilities_payload(studio);
        p.disc_attached = app.disc.is_some() || app.config.disc_dir.is_some();
        p.static_ui = app.previews.is_some();
        if app.config.read_only && studio.engine_host_kind == EngineHostKind::DynamicFfi {
            p.binary_ws = false;
        }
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

async fn public_capabilities(State(app): State<App>) -> Json<CapabilitiesResponse> {
    Json(CapabilitiesResponse { schema: 1, studio: false, workspaces: Vec::new(), engine_backend: None, disc_attached: false, static_ui: app.previews.is_some(), binary_ws: false, sse_events: false })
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

fn apply_cors(response: &mut Response, origin: Option<&str>, allowlist: &[String], methods: &'static str) {
    if let Some(orig) = origin
        && is_allowed_cors_origin(orig, allowlist)
        && let Ok(val) = HeaderValue::from_str(orig)
    {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static(methods));
        headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type, Authorization"));
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
}

async fn public_method_guard(request: Request, next: Next) -> Response {
    match *request.method() {
        Method::GET | Method::HEAD => next.run(request).await,
        Method::OPTIONS => {
            let path = request.uri().path();
            if path == "/api/v1" || path.starts_with("/api/v1/") { next.run(request).await } else { (StatusCode::NO_CONTENT, [(header::ALLOW, PUBLIC_ALLOW_METHODS)]).into_response() }
        }
        _ => (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, PUBLIC_ALLOW_METHODS), (header::CACHE_CONTROL, "no-store")]).into_response(),
    }
}

async fn public_api_guard(State(app): State<App>, request: Request, next: Next) -> Response {
    let origin = request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_owned);
    if request.method() == Method::OPTIONS {
        let mut resp = (StatusCode::NO_CONTENT, [(header::ALLOW, PUBLIC_ALLOW_METHODS)]).into_response();
        apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins, PUBLIC_ALLOW_METHODS);
        return resp;
    }
    let mut response = next.run(request).await;
    apply_cors(&mut response, origin.as_deref(), &app.config.cors_origins, PUBLIC_ALLOW_METHODS);
    response
}

fn reject_cross_origin_write(request: &Request, origin: Option<&str>, allowlist: &[String]) -> Option<Response> {
    let headers = request.headers();
    if !origin.is_some_and(|orig| is_allowed_cors_origin(orig, allowlist)) {
        if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).is_some_and(|site| site.eq_ignore_ascii_case("cross-site")) {
            return Some(json_error(StatusCode::FORBIDDEN, "cross-site mutating request blocked"));
        }
        if let Some(orig) = origin
            && !headers.get(header::HOST).and_then(|v| v.to_str().ok()).is_some_and(|host| origin_matches_host(orig, host))
        {
            return Some(json_error(StatusCode::FORBIDDEN, "origin mismatch on mutating request"));
        }
    }
    if let Some(ct) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        let lower = ct.trim().to_ascii_lowercase();
        if lower.starts_with("application/x-www-form-urlencoded") || lower.starts_with("text/html") {
            return Some(json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported content-type for mutating API request"));
        }
    }
    None
}

async fn api_guard(State(app): State<App>, request: Request, next: Next) -> Response {
    let origin = request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_owned);
    if request.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins, STUDIO_CORS_METHODS);
        return resp;
    }

    // The native frame socket also accepts editor commands after its GET upgrade.
    let native_socket = request.uri().path() == "/studio/engine/ws" && app.studio.as_ref().is_some_and(|studio| studio.engine_host_kind == EngineHostKind::DynamicFfi);
    if native_socket || !matches!(*request.method(), Method::GET | Method::HEAD) {
        if app.config.read_only {
            let mut resp = json_error(StatusCode::FORBIDDEN, "server is running in read-only mode");
            apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins, STUDIO_CORS_METHODS);
            return resp;
        }

        if let Some(expected) = app.config.auth_token.as_deref().filter(|t| !t.is_empty()) {
            let provided = request.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
            if !provided.is_some_and(|tok| ct_eq(tok.as_bytes(), expected.as_bytes())) {
                let mut resp = json_error(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
                apply_cors(&mut resp, origin.as_deref(), &app.config.cors_origins, STUDIO_CORS_METHODS);
                return resp;
            }
        } else if let Some(rejection) = reject_cross_origin_write(&request, origin.as_deref(), &app.config.cors_origins) {
            return rejection;
        }
    }

    let mut response = next.run(request).await;
    apply_cors(&mut response, origin.as_deref(), &app.config.cors_origins, STUDIO_CORS_METHODS);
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

pub(crate) fn read_text(root: &Dir, path: &str) -> Option<String> {
    use std::io::Read;
    let mut file = open(root, path).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    Some(text)
}

fn file_response(file: File, mime: &str) -> Result<Response> {
    let len = file.metadata().map_err(status)?.len();
    let body = Body::from_stream(ReaderStream::with_capacity(tokio::fs::File::from_std(file), 65536));
    Ok(([(header::CONTENT_TYPE, mime), (header::CONTENT_LENGTH, &len.to_string())], body).into_response())
}

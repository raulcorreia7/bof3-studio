// SPDX-License-Identifier: LicenseRef-MITNC-1.0
use std::net::SocketAddr;

use axum::serve::ListenerExt;
use bof3_studio_server::{Config, CoopCoepMode, DualRouters, EditorSource, NativeEditor, dual_routers, router};
use pico_args::Arguments;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn option<T: std::str::FromStr>(args: &mut Arguments, flag: &'static str, variable: &str) -> Result<Option<T>, Box<dyn std::error::Error>>
where
    T::Err: std::fmt::Display,
{
    if let Some(value) = args.opt_value_from_str(flag)? {
        return Ok(Some(value));
    }
    match std::env::var(variable) {
        Ok(value) if !value.is_empty() => Ok(Some(value.parse().map_err(|error| format!("{variable}: {error}"))?)),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{variable} must be UTF-8").into()),
        _ => Ok(None),
    }
}

fn bool_option(args: &mut Arguments, flag: &'static str, variable: &str) -> Result<bool, Box<dyn std::error::Error>> {
    if args.contains(flag) {
        return Ok(true);
    }
    match std::env::var(variable) {
        Ok(value) if !value.is_empty() => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => Err(format!("{variable}: invalid boolean {other:?}").into()),
        },
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{variable} must be UTF-8").into()),
        _ => Ok(false),
    }
}

fn csv_option(args: &mut Arguments, flag: &'static str, variable: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let raw: Option<String> = option(args, flag, variable)?;
    Ok(raw.map(|s| s.split(',').map(str::trim).filter(|item| !item.is_empty()).map(str::to_owned).collect()).unwrap_or_default())
}

fn native_editor(args: &mut Arguments, bind: SocketAddr, allow_remote: bool, auth_token: Option<&str>) -> Result<Option<NativeEditor>, Box<dyn std::error::Error>> {
    let library = args.opt_value_from_str("--editor-host")?;
    let game_module = args.opt_value_from_str("--game-module")?;
    let mut packs = args.values_from_str("--editor-pack")?;
    let source = match (packs.len(), args.opt_value_from_str("--editor-disc")?) {
        (0, None) => None,
        (1, None) => packs.pop().map(EditorSource::Pack),
        (0, Some(disc)) => Some(EditorSource::Disc(disc)),
        (_, Some(disc)) => Some(EditorSource::Preview { disc, packs }),
        (_, None) => return Err("multiple --editor-pack paths require --editor-disc".into()),
    };
    let has_token = auth_token.is_some_and(|token| !token.is_empty());
    match (library, game_module, source) {
        (None, None, None) => {
            if allow_remote && !has_token {
                return Err("--allow-remote-editor requires --auth-token".into());
            }
            Ok(None)
        }
        (Some(library), Some(game_module), source) if bind.ip().is_loopback() => Ok(Some(NativeEditor { library, game_module, source })),
        (Some(library), Some(game_module), source) if allow_remote => {
            if !has_token {
                return Err("--allow-remote-editor requires --auth-token".into());
            }
            Ok(Some(NativeEditor { library, game_module, source }))
        }
        (Some(_), Some(_), _) => Err("native authoring requires a loopback --bind address".into()),
        _ => Err("provide both --editor-host LIBRARY and --game-module MODULE for native authoring".into()),
    }
}

fn validate_binds(bind: SocketAddr, public_bind: Option<SocketAddr>) -> Result<(), bof3_studio_server::error::Bind> {
    if let Some(addr) = public_bind
        && addr == bind
        && addr.port() != 0
    {
        return Err(bof3_studio_server::error::Bind::Collision { addr });
    }
    Ok(())
}

fn enable_nodelay(socket: &mut TcpStream) {
    if let Err(error) = socket.set_nodelay(true) {
        eprintln!("TCP_NODELAY failed: {error}");
    }
}

async fn bind_listener(addr: SocketAddr, label: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(addr).await?;
    eprintln!("{label} listening on http://{}", listener.local_addr()?);
    Ok(listener)
}

async fn wait_for_stop(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

#[test]
fn validate_binds_rejects_colliding_ports() {
    let studio: SocketAddr = ([127, 0, 0, 1], 8765).into();
    let public: SocketAddr = ([127, 0, 0, 1], 8083).into();
    let ephemeral: SocketAddr = ([127, 0, 0, 1], 0).into();
    assert_eq!(validate_binds(studio, None), Ok(()));
    assert_eq!(validate_binds(studio, Some(public)), Ok(()));
    assert_eq!(validate_binds(ephemeral, Some(ephemeral)), Ok(()));
    assert_eq!(validate_binds(studio, Some(studio)), Err(bof3_studio_server::error::Bind::Collision { addr: studio }));
}

#[test]
fn native_authoring_requires_explicit_local_flags() {
    let parse = |ip: [u8; 4], flags: &[&str], allow_remote: bool, token: Option<&str>| {
        let mut args = Arguments::from_vec(flags.iter().map(Into::into).collect());
        native_editor(&mut args, (ip, 8080).into(), allow_remote, token)
    };
    let loopback = [127, 0, 0, 1];
    let host = ["--editor-host", "libhost", "--game-module", "game"];
    assert!(parse(loopback, &[], false, None).unwrap().is_none());
    let editor = parse(loopback, &host, false, None).unwrap().unwrap();
    assert_eq!(editor.library, std::path::Path::new("libhost"));
    assert_eq!(editor.game_module, std::path::Path::new("game"));
    assert!(editor.source.is_none());
    assert!(parse([0; 4], &host, false, None).is_err());
    assert_eq!(parse([0; 4], &host, true, None).err().map(|e| e.to_string()), Some("--allow-remote-editor requires --auth-token".into()));
    assert_eq!(parse([0; 4], &host, true, Some("")).err().map(|e| e.to_string()), Some("--allow-remote-editor requires --auth-token".into()));
    assert!(parse([0; 4], &host, true, Some("secret-token")).unwrap().is_some());
    assert!(parse(loopback, &["--editor-disc", "source"], false, None).is_err());
    let mounted = parse(loopback, &[&host[..], &["--editor-disc", "source", "--editor-pack", "pack"]].concat(), false, None).unwrap().unwrap();
    assert!(matches!(mounted.source, Some(EditorSource::Preview {disc, packs}) if disc == std::path::Path::new("source") && packs == [std::path::Path::new("pack")]));
    let preview = parse(loopback, &[&host[..], &["--editor-disc", "game data"]].concat(), false, None).unwrap().unwrap();
    assert!(matches!(preview.source, Some(EditorSource::Disc(disc)) if disc == std::path::Path::new("game data")));
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM listener");
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.expect("install interrupt listener");
}

fn load_config(args: &mut Arguments) -> Result<(SocketAddr, Option<SocketAddr>, Config), Box<dyn std::error::Error>> {
    let bind: SocketAddr = option(args, "--bind", "BOF3_BIND")?.unwrap_or(([127, 0, 0, 1], 8080).into());
    let public_bind: Option<SocketAddr> = option(args, "--public-bind", "BOF3_PUBLIC_BIND")?;
    validate_binds(bind, public_bind)?;
    let auth_token: Option<String> = option(args, "--auth-token", "BOF3_AUTH_TOKEN")?;
    let allow_remote_editor = bool_option(args, "--allow-remote-editor", "BOF3_ALLOW_REMOTE_EDITOR")?;
    let config = Config {
        data_dir: option(args, "--data-dir", "BOF3_DATA_DIR")?,
        disc: option(args, "--disc", "BOF3_DISC")?,
        sector_size: option(args, "--sector-size", "BOF3_SECTOR_SIZE")?,
        serial: option(args, "--serial", "BOF3_SERIAL")?,
        cue_text: option::<std::path::PathBuf>(args, "--cue", "BOF3_CUE")?.map(std::fs::read_to_string).transpose()?,
        slices_dir: option(args, "--slices-dir", "BOF3_SLICES_DIR")?,
        mods_dir: option(args, "--mods-dir", "BOF3_MODS_DIR")?,
        saves_dir: option(args, "--saves-dir", "BOF3_SAVES_DIR")?,
        vfs_dir: option(args, "--vfs-dir", "BOF3_VFS_DIR")?,
        previews_dir: option(args, "--previews-dir", "BOF3_PREVIEWS_DIR")?,
        private_dir: option(args, "--private-dir", "BOF3_PRIVATE_DIR")?,
        engine_dir: option(args, "--engine-dir", "BOF3_ENGINES_DIR")?,
        default_engine: option(args, "--default-engine", "BOF3_DEFAULT_ENGINE")?,
        engine_bin: option(args, "--engine-bin", "BOF3_ENGINE_BIN")?,
        native_editor: native_editor(args, bind, allow_remote_editor, auth_token.as_deref())?,
        workspace_dir: option(args, "--workspace", "BOF3_WORKSPACE_DIR")?,
        disc_dir: option(args, "--disc-dir", "BOF3_DISC_DIR")?,
        public_url: option(args, "--public-url", "BOF3_PUBLIC_URL")?,
        public_site_url: option(args, "--public-site-url", "BOF3_PUBLIC_SITE_URL")?,
        site_name: option(args, "--site-name", "BOF3_SITE_NAME")?,
        cors_origins: csv_option(args, "--cors-origins", "BOF3_CORS_ORIGINS")?,
        coop_coep: option::<CoopCoepMode>(args, "--coop-coep", "BOF3_COOP_COEP")?.unwrap_or_default(),
        cache_mb: option(args, "--cache-mb", "BOF3_CACHE_MB")?,
        read_only: bool_option(args, "--read-only", "BOF3_READ_ONLY")?,
        auth_token,
        mod_catalog_url: option(args, "--mod-catalog-url", "BOF3_MOD_CATALOG_URL")?,
        remaster_work: option(args, "--remaster-work", "BOF3_REMASTER_WORK")?,
        remaster_out: option(args, "--remaster-out", "BOF3_REMASTER_OUT")?,
        modpacks_dir: option(args, "--modpacks-dir", "BOF3_MODPACKS_DIR")?,
    };
    Ok((bind, public_bind, config))
}

async fn serve_dual(bind: SocketAddr, public_addr: SocketAddr, config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let DualRouters { studio, public } = dual_routers(config)?;
    let studio_listener = bind_listener(bind, "Studio").await?.tap_io(enable_nodelay);
    let public_listener = bind_listener(public_addr, "Public previews").await?.tap_io(enable_nodelay);
    let (stop_tx, stop_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        shutdown().await;
        let _ = stop_tx.send(true);
    });
    let studio_srv = axum::serve(studio_listener, studio).with_graceful_shutdown(wait_for_stop(stop_rx.clone()));
    let public_srv = axum::serve(public_listener, public).with_graceful_shutdown(wait_for_stop(stop_rx));
    let result = tokio::try_join!(studio_srv, public_srv);
    signal_task.abort();
    result?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Arguments::from_env();
    if args.contains(["-h", "--help"]) {
        println!(
            "bof3-studio-server [--bind 127.0.0.1:8080] [--public-bind ADDR] [--data-dir DIR] [--disc IMAGE] [--sector-size BYTES] [--serial ID] [--cue FILE] [--slices-dir DIR] [--mods-dir DIR] [--saves-dir DIR] [--vfs-dir DIR] [--previews-dir DIR] [--private-dir DIR] [--engine-dir DIR] [--default-engine NAME] [--engine-bin FILE] [--workspace DIR] [--disc-dir DIR] [--remaster-work DIR] [--remaster-out DIR] [--modpacks-dir DIR] [--public-url URL] [--public-site-url URL] [--site-name NAME] [--cors-origins CSV] [--coop-coep auto|on|off] [--cache-mb MB] [--read-only] [--auth-token TOKEN] [--allow-remote-editor] [--mod-catalog-url URL]"
        );
        println!(
            "Native authoring (Unix, --features editor-ffi): --workspace DIR --editor-host LIBRARY --game-module MODULE [--editor-disc SOURCE] [--editor-pack DIR_OR_ZIP]... Loopback by default; --allow-remote-editor requires --auth-token."
        );
        return Ok(());
    }

    let (bind, public_bind, config) = load_config(&mut args)?;
    if !args.finish().is_empty() {
        return Err("unexpected argument, see --help".into());
    }
    if let Some(public_addr) = public_bind {
        return serve_dual(bind, public_addr, config).await;
    }
    let app = router(config)?;
    let listener = bind_listener(bind, "Studio").await?.tap_io(enable_nodelay);
    axum::serve(listener, app).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

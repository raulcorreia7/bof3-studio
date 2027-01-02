use std::net::SocketAddr;

use axum::serve::ListenerExt;
use bof3_studio_server::{Config, CoopCoepMode, EditorSource, NativeEditor, router};
use pico_args::Arguments;
use tokio::net::TcpListener;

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

fn native_editor(args: &mut Arguments, bind: SocketAddr) -> Result<Option<NativeEditor>, Box<dyn std::error::Error>> {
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
    match (library, game_module, source) {
        (None, None, None) => Ok(None),
        (Some(library), Some(game_module), source) if bind.ip().is_loopback() => Ok(Some(NativeEditor { library, game_module, source })),
        (Some(_), Some(_), _) => Err("native authoring requires a loopback --bind address".into()),
        _ => Err("provide both --editor-host LIBRARY and --game-module MODULE for native authoring".into()),
    }
}

#[test]
fn native_authoring_requires_explicit_local_flags() {
    let parse = |ip: [u8; 4], flags: &[&str]| {
        let mut args = Arguments::from_vec(flags.iter().map(Into::into).collect());
        native_editor(&mut args, (ip, 8080).into())
    };
    let loopback = [127, 0, 0, 1];
    let host = ["--editor-host", "libhost", "--game-module", "game"];
    assert!(parse(loopback, &[]).unwrap().is_none());
    let editor = parse(loopback, &host).unwrap().unwrap();
    assert_eq!(editor.library, std::path::Path::new("libhost"));
    assert_eq!(editor.game_module, std::path::Path::new("game"));
    assert!(editor.source.is_none());
    assert!(parse([0; 4], &host).is_err());
    assert!(parse(loopback, &["--editor-disc", "source"]).is_err());
    let mounted = parse(loopback, &[&host[..], &["--editor-disc", "source", "--editor-pack", "pack"]].concat()).unwrap().unwrap();
    assert!(matches!(mounted.source, Some(EditorSource::Preview {disc, packs}) if disc == std::path::Path::new("source") && packs == [std::path::Path::new("pack")]));
    let preview = parse(loopback, &[&host[..], &["--editor-disc", "game data"]].concat()).unwrap().unwrap();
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Arguments::from_env();
    if args.contains(["-h", "--help"]) {
        println!(
            "bof3-studio-server [--bind 127.0.0.1:8080] [--data-dir DIR] [--disc IMAGE] [--sector-size BYTES] [--serial ID] [--cue FILE] [--slices-dir DIR] [--mods-dir DIR] [--saves-dir DIR] [--vfs-dir DIR] [--previews-dir DIR] [--private-dir DIR] [--engine-dir DIR] [--default-engine NAME] [--engine-bin FILE] [--workspace DIR] [--disc-dir DIR] [--remaster-work DIR] [--remaster-out DIR] [--modpacks-dir DIR] [--public-url URL] [--site-name NAME] [--cors-origins CSV] [--coop-coep auto|on|off] [--cache-mb MB] [--read-only] [--auth-token TOKEN] [--mod-catalog-url URL]"
        );
        println!("Native authoring (Unix, --features editor-ffi): --workspace DIR --editor-host LIBRARY --game-module MODULE [--editor-disc SOURCE] [--editor-pack DIR_OR_ZIP]... Loopback only.");
        return Ok(());
    }

    let bind: SocketAddr = option(&mut args, "--bind", "BOF3_BIND")?.unwrap_or(([127, 0, 0, 1], 8080).into());
    let config = Config {
        data_dir: option(&mut args, "--data-dir", "BOF3_DATA_DIR")?,
        disc: option(&mut args, "--disc", "BOF3_DISC")?,
        sector_size: option(&mut args, "--sector-size", "BOF3_SECTOR_SIZE")?,
        serial: option(&mut args, "--serial", "BOF3_SERIAL")?,
        cue_text: option::<std::path::PathBuf>(&mut args, "--cue", "BOF3_CUE")?.map(std::fs::read_to_string).transpose()?,
        slices_dir: option(&mut args, "--slices-dir", "BOF3_SLICES_DIR")?,
        mods_dir: option(&mut args, "--mods-dir", "BOF3_MODS_DIR")?,
        saves_dir: option(&mut args, "--saves-dir", "BOF3_SAVES_DIR")?,
        vfs_dir: option(&mut args, "--vfs-dir", "BOF3_VFS_DIR")?,
        previews_dir: option(&mut args, "--previews-dir", "BOF3_PREVIEWS_DIR")?,
        private_dir: option(&mut args, "--private-dir", "BOF3_PRIVATE_DIR")?,
        engine_dir: option(&mut args, "--engine-dir", "BOF3_ENGINES_DIR")?,
        default_engine: option(&mut args, "--default-engine", "BOF3_DEFAULT_ENGINE")?,
        engine_bin: option(&mut args, "--engine-bin", "BOF3_ENGINE_BIN")?,
        native_editor: native_editor(&mut args, bind)?,
        workspace_dir: option(&mut args, "--workspace", "BOF3_WORKSPACE_DIR")?,
        disc_dir: option(&mut args, "--disc-dir", "BOF3_DISC_DIR")?,
        public_url: option(&mut args, "--public-url", "BOF3_PUBLIC_URL")?,
        site_name: option(&mut args, "--site-name", "BOF3_SITE_NAME")?,
        cors_origins: csv_option(&mut args, "--cors-origins", "BOF3_CORS_ORIGINS")?,
        coop_coep: option::<CoopCoepMode>(&mut args, "--coop-coep", "BOF3_COOP_COEP")?.unwrap_or_default(),
        cache_mb: option(&mut args, "--cache-mb", "BOF3_CACHE_MB")?,
        read_only: bool_option(&mut args, "--read-only", "BOF3_READ_ONLY")?,
        auth_token: option(&mut args, "--auth-token", "BOF3_AUTH_TOKEN")?,
        mod_catalog_url: option(&mut args, "--mod-catalog-url", "BOF3_MOD_CATALOG_URL")?,
        remaster_work: option(&mut args, "--remaster-work", "BOF3_REMASTER_WORK")?,
        remaster_out: option(&mut args, "--remaster-out", "BOF3_REMASTER_OUT")?,
        modpacks_dir: option(&mut args, "--modpacks-dir", "BOF3_MODPACKS_DIR")?,
    };
    if !args.finish().is_empty() {
        return Err("unexpected argument, see --help".into());
    }

    let app = router(config)?;
    let listener = TcpListener::bind(bind).await?;
    eprintln!("Studio listening on http://{}", listener.local_addr()?);
    let listener = listener.tap_io(|socket| {
        if let Err(error) = socket.set_nodelay(true) {
            eprintln!("TCP_NODELAY failed: {error}");
        }
    });
    axum::serve(listener, app).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

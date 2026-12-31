use std::net::SocketAddr;

use axum::serve::ListenerExt;
use bof3_studio_server::{Config, CoopCoepMode, router};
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

use std::net::SocketAddr;

use axum::serve::ListenerExt;
use bof3_studio_server::{Config, router};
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
            "bof3-studio-server [--bind 127.0.0.1:8080] [--disc IMAGE] [--sector-size BYTES] [--serial ID] [--cue FILE] [--slices-dir DIR] [--mods-dir DIR] [--vfs-dir DIR] [--previews-dir DIR] [--private-dir DIR] [--engine-dir DIR] [--default-engine NAME] [--engine-bin FILE] [--workspace DIR] [--disc-dir DIR]"
        );
        return Ok(());
    }

    let bind: SocketAddr = option(&mut args, "--bind", "BOF3_BIND")?.unwrap_or(([127, 0, 0, 1], 8080).into());
    let config = Config {
        disc: option(&mut args, "--disc", "BOF3_DISC")?,
        sector_size: option(&mut args, "--sector-size", "BOF3_SECTOR_SIZE")?,
        serial: option(&mut args, "--serial", "BOF3_SERIAL")?,
        cue_text: option::<std::path::PathBuf>(&mut args, "--cue", "BOF3_CUE")?.map(std::fs::read_to_string).transpose()?,
        slices_dir: option(&mut args, "--slices-dir", "BOF3_SLICES_DIR")?,
        mods_dir: option(&mut args, "--mods-dir", "BOF3_MODS_DIR")?,
        vfs_dir: option(&mut args, "--vfs-dir", "BOF3_VFS_DIR")?,
        previews_dir: option(&mut args, "--previews-dir", "BOF3_PREVIEWS_DIR")?,
        private_dir: option(&mut args, "--private-dir", "BOF3_PRIVATE_DIR")?,
        engine_dir: option(&mut args, "--engine-dir", "BOF3_ENGINES_DIR")?,
        default_engine: option(&mut args, "--default-engine", "BOF3_DEFAULT_ENGINE")?,
        engine_bin: args.opt_value_from_str("--engine-bin")?,
        workspace_dir: option(&mut args, "--workspace", "BOF3_WORKSPACE_DIR")?,
        disc_dir: option(&mut args, "--disc-dir", "BOF3_DISC_DIR")?,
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

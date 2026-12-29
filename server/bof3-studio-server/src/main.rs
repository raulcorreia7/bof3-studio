use std::net::SocketAddr;

use bof3_studio_server::{Config, router};
use pico_args::Arguments;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = Arguments::from_env();
    if args.contains(["-h", "--help"]) {
        println!(
            "bof3-studio-server [--bind 127.0.0.1:8080] [--disc IMAGE] [--sector-size BYTES] [--serial ID] [--cue FILE] [--slices-dir DIR] [--mods-dir DIR] [--vfs-dir DIR] [--previews-dir DIR] [--engine-dir DIR] [--engine-bin FILE]"
        );
        return Ok(());
    }

    let bind: SocketAddr = args.opt_value_from_str("--bind")?.unwrap_or(([127, 0, 0, 1], 8080).into());
    let config = Config {
        disc: args.opt_value_from_str("--disc")?,
        sector_size: args.opt_value_from_str("--sector-size")?,
        serial: args.opt_value_from_str("--serial")?,
        cue_text: args.opt_value_from_str::<_, std::path::PathBuf>("--cue")?.map(std::fs::read_to_string).transpose()?,
        slices_dir: args.opt_value_from_str("--slices-dir")?,
        mods_dir: args.opt_value_from_str("--mods-dir")?,
        vfs_dir: args.opt_value_from_str("--vfs-dir")?,
        previews_dir: args.opt_value_from_str("--previews-dir")?,
        engine_dir: args.opt_value_from_str("--engine-dir")?,
        engine_bin: args.opt_value_from_str("--engine-bin")?,
    };
    if !args.finish().is_empty() {
        return Err("unexpected argument, see --help".into());
    }

    let app = router(config)?;
    let listener = TcpListener::bind(bind).await?;
    eprintln!("Studio listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

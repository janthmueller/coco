use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "cocod", version, about = "Run the CoCo orchestration daemon")]
struct Args {
    #[arg(long, hide = true, value_parser = ["setup", "provision", "identity", "request", "launch", "bridge"])]
    worker_mode: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(mode) = args.worker_mode {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(coco::run_worker_from_env(&mode));
        // A bridge can see native EOF while its stdio reader is still blocked.
        runtime.shutdown_timeout(std::time::Duration::from_millis(200));
        return result;
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(coco::run_daemon_from_env())
}

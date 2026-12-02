use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use clap::Parser;

use akibiyori_preview_supervisor::{Options, RunEvent, run};

#[derive(Debug, Parser)]
#[command(about = "Rebuild and supervise Akibiyori's real preview CLI")]
struct Args {
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    #[arg(long, conflicts_with = "config")]
    manifest: Option<PathBuf>,
    #[arg(long, conflicts_with = "manifest")]
    config: Option<PathBuf>,
    #[arg(long, default_value = "")]
    prefix: String,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8000)]
    port: u16,
    #[arg(long = "expected-site")]
    expected_sites: Vec<String>,
    #[arg(long, default_value = "")]
    cobalt: String,
    #[arg(long, default_value = "")]
    pagefind: String,
    #[arg(long, default_value = "target/development/preview")]
    supervisor_target: PathBuf,
    #[arg(long, default_value = "target/development/engine")]
    engine_target: PathBuf,
    #[arg(long)]
    cargo: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let stopping = Arc::new(AtomicBool::new(false));
    let signal_flag = Arc::clone(&stopping);
    if let Err(error) = ctrlc::set_handler(move || signal_flag.store(true, Ordering::SeqCst)) {
        eprintln!("could not install shutdown handler: {error}");
        return ExitCode::FAILURE;
    }

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("could not determine current directory: {error}");
            return ExitCode::FAILURE;
        }
    };
    let options = match Options::new(
        args.repo,
        args.manifest,
        args.config,
        args.prefix,
        args.host,
        args.port,
        args.expected_sites,
        args.cobalt,
        args.pagefind,
        args.supervisor_target,
        args.engine_target,
        cwd,
    ) {
        Ok(options) => options.with_cargo(args.cargo.unwrap_or_else(|| {
            std::env::var_os("CARGO")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("cargo"))
        })),
        Err(error) => {
            eprintln!("invalid preview options: {error}");
            return ExitCode::FAILURE;
        }
    };

    let result = run(options, stopping, |event| match event {
        RunEvent::Ready { url, .. } => println!("Preview ready: {url}"),
        RunEvent::Building => eprintln!("Akibiyori source changed; rebuilding…"),
        RunEvent::CargoStarted { pid, .. } => eprintln!("Cargo build started (pid {pid})."),
        RunEvent::CargoFinished { pid, success, .. } => {
            eprintln!("Cargo build {pid} finished (success: {success}).")
        }
        RunEvent::BuildFailed { message } => eprintln!("Akibiyori rebuild failed: {message}"),
        RunEvent::Starting { pid, .. } => eprintln!("Starting preview candidate (pid {pid})…"),
        RunEvent::StartFailed { message } => eprintln!("Replacement preview failed: {message}"),
        RunEvent::Rebuilt => eprintln!("Preview rebuilt and ready."),
        RunEvent::Stopped { message } => eprintln!("Preview stopped: {message}"),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("preview supervisor failed: {error}");
            ExitCode::FAILURE
        }
    }
}

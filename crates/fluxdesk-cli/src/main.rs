use anyhow::Result;
use clap::{Parser, Subcommand};
use fluxdesk_core::FluxDeskEngine;
use fluxdesk_core::runtime::RuntimeKind;
use fluxdesk_platform::FluxDeskPaths;

#[derive(Parser)]
#[command(name = "fluxdesk-cli", about = "FluxDesk headless diagnostics and runtime CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect local device identity, ports, permissions, displays, and detected runtimes
    Doctor,
    /// Download and verify official runtime binaries (with GitHub -> mirror fallback)
    Install {
        /// Runtime to install: easytier, sunshine, moonlight, or all
        target: String,
    },
    /// Run background FluxDesk daemon (LAN discovery, Control Protocol v1, EasyTier, Sunshine)
    Serve,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let paths = FluxDeskPaths::discover()?;
    let mut engine = FluxDeskEngine::init(paths)?;

    match cli.command {
        Commands::Doctor => {
            let caps = engine.build_local_capabilities();
            let perms = engine.permissions();
            let out = serde_json::json!({
                "capabilities": caps,
                "permissions": perms,
                "config_file": engine.paths.config_file(),
                "runtime_dir": engine.paths.runtime_dir,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Commands::Install { target } => {
            let targets = match target.to_ascii_lowercase().as_str() {
                "easytier" => vec![RuntimeKind::EasyTier],
                "sunshine" => vec![RuntimeKind::Sunshine],
                "moonlight" => vec![RuntimeKind::Moonlight],
                "all" => vec![
                    RuntimeKind::EasyTier,
                    RuntimeKind::Sunshine,
                    RuntimeKind::Moonlight,
                ],
                other => anyhow::bail!("unknown runtime target: {other}"),
            };
            for kind in targets {
                println!("Installing {:?}...", kind);
                let version = engine.ensure_runtime(kind).await?;
                println!("Installed {:?} {}", kind, version);
            }
        }
        Commands::Serve => {
            engine.start_services().await?;
            println!(
                "FluxDesk daemon running (device_id={}, slot={}). Press Ctrl+C to stop.",
                engine.identity.device_id(),
                engine.local_slot()
            );
            tokio::signal::ctrl_c().await?;
        }
    }

    Ok(())
}

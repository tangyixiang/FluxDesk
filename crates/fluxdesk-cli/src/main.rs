use anyhow::Result;
use clap::{Parser, Subcommand};
use fluxdesk_core::{
    FluxDeskEngine, load_or_probe_capabilities, parse_codec_backend_name,
    probe_available_encoder_backends, probe_hardware_decoders, run_codec_probe_cli,
};
use fluxdesk_platform::{
    FluxDeskPaths, is_running_as_system, is_secure_desktop_active, probe_windows_iddcx_driver,
    restore_physical_display_topology,
};
use fluxdesk_service::{
    ServiceIpcRequest, current_privilege_mode, dispatch_sas, install_system_service,
    query_system_service_status, run_host_worker, run_system_service, send_ipc_request,
    uninstall_system_service,
};

#[derive(Parser)]
#[command(name = "fluxdesk-cli", about = "FluxDesk headless diagnostics and daemon CLI")]
struct Cli {
    /// Internal isolated codec probe mode invoked by the GUI or diagnostics
    #[arg(long = "probe-codecs")]
    probe_codecs: bool,
    #[arg(long = "out")]
    probe_out: Option<std::path::PathBuf>,
    #[arg(long = "backend")]
    probe_backend: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect identity, privilege mode, encoders/decoders, displays, VDD, permissions, and sidecars
    Doctor,
    /// Run background FluxDesk daemon in the current user session
    Serve,
    /// Manage elevated Session 0 Windows Service / macOS launchd host daemon
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Emergency recovery: restore physical monitor topology if blanked by privacy screen
    RestoreDisplays,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Install and start FluxDeskService (requires Administrator / root privileges)
    Install,
    /// Stop and remove FluxDeskService
    Uninstall,
    /// Query service installation state and IPC status
    Status,
    /// Internal entrypoint invoked by Windows Service Control Manager (Session 0)
    Run,
    /// Internal entrypoint invoked as SYSTEM-projected interactive session worker
    Worker,
    /// Trigger Ctrl+Alt+Del (SendSAS) via native SYSTEM call or hardened service IPC
    SendSas,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.probe_codecs {
        let out = cli
            .probe_out
            .ok_or_else(|| anyhow::anyhow!("--probe-codecs requires --out <path>"))?;
        let filter = cli.probe_backend.as_deref().and_then(parse_codec_backend_name);
        run_codec_probe_cli(&out, filter)?;
        return Ok(());
    }
    let _log_dir = fluxdesk_platform::init_daily_file_logging(true);

    let Some(command) = cli.command else {
        anyhow::bail!("missing subcommand; run with --help for usage");
    };

    match command {
        Commands::Doctor => {
            let paths = FluxDeskPaths::discover()?;
            let (caps, perms) = FluxDeskEngine::inspect_readonly(&paths)?;
            let codec_cache = load_or_probe_capabilities(None);
            let out = serde_json::json!({
                "privilege_mode": format!("{:?}", current_privilege_mode()),
                "is_local_system": is_running_as_system(),
                "secure_desktop_active": is_secure_desktop_active(),
                "system_service_status": query_system_service_status(),
                "encoder_backends": probe_available_encoder_backends(),
                "hardware_decoders": probe_hardware_decoders(),
                "codec_probe_cache": codec_cache,
                "windows_iddcx_vdd_node": probe_windows_iddcx_driver(),
                "capabilities": caps,
                "permissions": perms,
                "config_file": paths.config_file(),
                "runtime_dir": paths.runtime_dir,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Commands::Serve => {
            let paths = FluxDeskPaths::discover()?;
            let mut engine = FluxDeskEngine::init(paths)?;
            engine.start_services().await?;
            println!(
                "FluxDesk daemon running (device_id={}, quic_port={}). Press Ctrl+C to stop.",
                engine.identity.device_id(),
                engine.config.read().unwrap().host.quic_port
            );
            tokio::signal::ctrl_c().await?;
        }
        Commands::Service { action } => match action {
            ServiceAction::Install => {
                let exe = std::env::current_exe()?;
                install_system_service(&exe)?;
                println!("FluxDesk system service installed and started.");
            }
            ServiceAction::Uninstall => {
                uninstall_system_service()?;
                println!("FluxDesk system service uninstalled.");
            }
            ServiceAction::Status => {
                let scm_status = query_system_service_status();
                let ipc_status = send_ipc_request(&ServiceIpcRequest::QueryStatus).ok();
                let out = serde_json::json!({
                    "service_status": scm_status,
                    "privilege_mode": format!("{:?}", current_privilege_mode()),
                    "ipc": ipc_status,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            ServiceAction::Run => {
                run_system_service()?;
            }
            ServiceAction::Worker => {
                run_host_worker().await?;
            }
            ServiceAction::SendSas => {
                dispatch_sas()?;
                println!("SendSAS dispatched.");
            }
        },
        Commands::RestoreDisplays => {
            restore_physical_display_topology()?;
            println!("Physical display topology restored.");
        }
    }

    Ok(())
}

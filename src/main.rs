use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use tomato_router::config::{ValidationIssue, is_loopback_listen};
use tomato_router::state::Shutdown;
use tomato_router::{Config, build_app, codex, server, state::AppState, tui};
use tracing_subscriber::EnvFilter;

/// Frozen exit-code contract (`docs/plans/2026-12-01-m0-agent-integration.md` §R4.3).
///
/// `2` (usage error) is produced by clap itself and is not emitted here.
const EXIT_OK: u8 = 0;
const EXIT_INVALID_CONFIG: u8 = 1;
const EXIT_ALREADY_RUNNING: u8 = 3;

#[derive(Debug, Parser)]
#[command(
    name = "tomato_router",
    version,
    about = "Strict-priority OpenAI-compatible gateway (Responses + Chat Completions)"
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(
        short,
        long,
        default_value = "config/tomato.toml",
        env = "TOMATO_CONFIG"
    )]
    config: PathBuf,

    /// Validate the configuration, print a summary, and exit.
    #[arg(long)]
    check: bool,

    /// With `--check`, skip secret resolution. Use this when validating a config
    /// that will be launched with secrets injected by another process.
    #[arg(long)]
    structure_only: bool,

    /// With `--check`, print a machine-readable JSON result instead of a summary.
    #[arg(long)]
    check_json: bool,

    /// Override `server.listen` from the configuration file.
    #[arg(long)]
    listen: Option<String>,

    /// Exit gracefully when this process id disappears. Only pass this in
    /// managed mode; attached instances must outlive their launcher.
    #[arg(long)]
    parent_pid: Option<u32>,

    /// Log filter (overrides RUST_LOG).
    #[arg(long, env = "RUST_LOG")]
    log: Option<String>,

    /// Emit JSON logs instead of human-readable logs.
    #[arg(long)]
    log_json: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Synchronize the local TomatoRouter provider into Codex config.toml.
    Codex(CodexCommand),

    /// Open the interactive terminal console.
    Tui(TuiArgs),
}

#[derive(Debug, Args)]
struct TuiArgs {
    /// Start the gateway immediately after the TUI opens.
    #[arg(long)]
    autostart: bool,
}

#[derive(Debug, Args)]
struct CodexCommand {
    #[command(subcommand)]
    command: CodexSubcommand,
}

#[derive(Debug, Subcommand)]
enum CodexSubcommand {
    /// Update Codex's user config while preserving unrelated settings.
    Sync(CodexSyncArgs),
}

#[derive(Debug, Args)]
struct CodexSyncArgs {
    /// Explicit path to Codex config.toml (also supports a WSL UNC path).
    #[arg(long)]
    codex_config: Option<PathBuf>,

    /// Codex home directory containing config.toml.
    #[arg(long)]
    codex_home: Option<PathBuf>,

    /// Codex provider id to update.
    #[arg(long, default_value = "tomato")]
    provider: String,

    /// Default Codex model. Defaults to the first routed or mapped model.
    #[arg(long)]
    model: Option<String>,

    /// Client-facing gateway URL. Defaults to server.listen plus /v1.
    #[arg(long)]
    base_url: Option<String>,

    /// Show the planned update without writing or creating a backup.
    #[arg(long)]
    dry_run: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(EXIT_INVALID_CONFIG)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    if let Some(Command::Tui(args)) = &cli.command {
        tui::run(tui::Options {
            config_path: cli.config.clone(),
            listen_override: cli.listen.clone(),
            log_filter: cli.log.clone(),
            autostart: args.autostart,
        })
        .await?;
        return Ok(ExitCode::from(EXIT_OK));
    }

    // `--check-json` implies `--check`: the only thing it can modify is the
    // output shape of a validation run.
    if cli.check || cli.check_json {
        return Ok(check_config(&cli));
    }

    if let Some(Command::Codex(CodexCommand {
        command: CodexSubcommand::Sync(args),
    })) = cli.command
    {
        init_tracing(cli.log.as_deref(), cli.log_json);
        let config = Config::load(&cli.config)?;
        let dry_run = args.dry_run;
        let plan = codex::sync(
            &config,
            &codex::SyncOptions {
                codex_config: args.codex_config,
                codex_home: args.codex_home,
                provider_id: args.provider,
                model: args.model,
                base_url: args.base_url,
                dry_run,
            },
        )?;
        println!(
            "Codex config {}: {}",
            if dry_run { "would update" } else { "updated" },
            plan.path.display()
        );
        println!(
            "provider={} model={} base_url={} wire_api=responses env_key={}",
            plan.provider_id,
            plan.model,
            plan.base_url,
            codex::DEFAULT_ENV_KEY
        );
        if let Some(backup) = plan.backup {
            println!("backup={}", backup.display());
        }
        if !plan.changed {
            println!("no changes needed");
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    init_tracing(cli.log.as_deref(), cli.log_json);

    let mut config = Config::load(&cli.config)?;
    if let Some(listen) = &cli.listen {
        config.server.listen = listen.clone();
    }

    let listen = config.server.listen.clone();
    let require_auth = config.server.require_auth;
    if !require_auth && !is_loopback_listen(&listen) {
        tracing::warn!(
            %listen,
            "server is listening on a non-loopback address without local authentication"
        );
    }

    let grace = Duration::from_millis(config.server.shutdown_grace_ms);
    let state = AppState::new(config, cli.config.clone())?;
    let shutdown = state.shutdown.clone();
    let instance_id = state.instance_id.clone();
    let app = build_app(state);

    let (listener, actual) = match server::bind(&listen).await {
        Ok(bound) => bound,
        Err(error) => {
            if let Some(existing) = server::probe_existing(&listen).await {
                // Exit code 3 is the contract Desk uses to switch from
                // "spawn" to "attach". Keep the message on stderr only.
                eprintln!(
                    "already running on :{} (pid {}, instance {}); refusing to start a second instance",
                    existing.port, existing.pid, existing.instance_id
                );
                return Ok(ExitCode::from(EXIT_ALREADY_RUNNING));
            }
            return Err(error);
        }
    };

    tracing::info!(
        listen = %actual,
        version = env!("CARGO_PKG_VERSION"),
        instance = %instance_id,
        "tomato_router listening"
    );

    if let Some(parent_pid) = cli.parent_pid {
        spawn_parent_watch(parent_pid, shutdown.clone());
    }

    let serving = server::serve(listener, app, wait_for_shutdown(shutdown.clone()));
    if grace.is_zero() {
        serving.await?;
    } else {
        tokio::select! {
            result = serving => result?,
            _ = async {
                shutdown.wait().await;
                tokio::time::sleep(grace).await;
            } => {
                // In-flight streams did not finish within the drain window.
                // Dropping `serving` aborts them rather than hanging forever.
                tracing::warn!(
                    grace_ms = grace.as_millis() as u64,
                    "shutdown drain timeout reached; dropping remaining connections"
                );
            }
        }
    }

    tracing::info!("tomato_router stopped");
    Ok(ExitCode::from(EXIT_OK))
}

fn check_config(cli: &Cli) -> ExitCode {
    let config = match Config::parse(&cli.config) {
        Ok(config) => config,
        Err(error) => {
            let issue = ValidationIssue::new("invalid_toml", None, format!("{error:#}"));
            return report_issues("structure", vec![issue], cli.check_json);
        }
    };

    let structure = config.structure_issues();
    if !structure.is_empty() {
        return report_issues("structure", structure, cli.check_json);
    }

    if !cli.structure_only {
        let runtime = config.runtime_issues();
        if !runtime.is_empty() {
            return report_issues("runtime", runtime, cli.check_json);
        }
    }

    if cli.check_json {
        let stage = if cli.structure_only {
            "structure"
        } else {
            "runtime"
        };
        println!("{}", json!({"ok": true, "stage": stage, "errors": []}));
    } else {
        for line in config.summary_lines() {
            println!("{line}");
        }
        if cli.structure_only {
            println!("note: --structure-only skipped secret resolution");
        }
    }
    ExitCode::from(EXIT_OK)
}

fn report_issues(stage: &str, issues: Vec<ValidationIssue>, json_output: bool) -> ExitCode {
    if json_output {
        let errors: Vec<Value> = issues.iter().map(ValidationIssue::to_json).collect();
        println!("{}", json!({"ok": false, "stage": stage, "errors": errors}));
    } else {
        for issue in &issues {
            eprintln!("{stage}: {} [{}]", issue.message, issue.code);
        }
    }
    ExitCode::from(EXIT_INVALID_CONFIG)
}

fn init_tracing(filter: Option<&str>, json: bool) {
    let filter = filter
        .map(str::to_string)
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| "tomato_router=info,tower_http=warn".to_string());
    let env_filter = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(std::io::stderr);
    if json {
        builder.json().flatten_event(true).init();
    } else {
        builder.init();
    }
}

/// Resolves when Ctrl+C, SIGTERM, or `/admin/shutdown` fires.
async fn wait_for_shutdown(shutdown: Shutdown) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = shutdown.wait() => {},
    }

    // Publish the signal so the drain timer in `run` starts for every path.
    shutdown.trigger();
}

/// Watch the launcher process and trigger a graceful shutdown when it exits.
///
/// A failure to open the process (insufficient rights, already gone) disables
/// the feature with a warning instead of exiting: killing a user-started
/// instance is far worse than leaving one orphan behind (risk R-6).
fn spawn_parent_watch(parent_pid: u32, shutdown: Shutdown) {
    tokio::task::spawn_blocking(move || {
        if watch_process(parent_pid) {
            tracing::info!(parent_pid, "parent process exited; shutting down");
            shutdown.trigger();
        }
    });
}

#[cfg(windows)]
fn watch_process(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: the handle is opened for synchronize-only access and closed on
    // every return path below.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            tracing::warn!(
                pid,
                "--parent-pid: cannot open the parent process; disabling the watcher"
            );
            return false;
        }
        loop {
            match WaitForSingleObject(handle, 2_000) {
                WAIT_OBJECT_0 => {
                    CloseHandle(handle);
                    return true;
                }
                // WAIT_TIMEOUT: still alive, keep polling.
                _ => continue,
            }
        }
    }
}

#[cfg(unix)]
fn watch_process(pid: u32) -> bool {
    loop {
        // SAFETY: `kill(pid, 0)` performs only an existence/permission check.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            // EPERM means the process exists but belongs to another user.
            if error.raw_os_error() != Some(libc::EPERM) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(not(any(windows, unix)))]
fn watch_process(_pid: u32) -> bool {
    tracing::warn!("--parent-pid is not supported on this platform");
    false
}

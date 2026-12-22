// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

mod alpha;
mod api;
mod auth;
mod commands;
mod config;
mod db;
mod desktop;
mod entities;
mod error;
mod integrations;
mod internal_api;
mod jobs;
mod license;
mod logging;
mod orchestrator;
mod pki;
mod platform;
mod pyjson;
mod repositories;
mod schemas;
mod secrets;
mod service;
mod services;
mod setup;
mod state;
mod version;
mod webserver;

use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{ArgGroup, Args, Parser};
use tokio_util::sync::CancellationToken;

use crate::config::Overrides;
use crate::desktop::rdp::{LOCAL_HOST, RdpConnection, RdpTarget};
use crate::desktop::viewer::{self, KeyboardHookMode};

/// Without a mode the process is a Windows service started by the Service Control Manager: the
/// service name says whether it is the orchestrator, the web server or a runner. On Linux the
/// systemd units pass `--orchestrator`, `--webserver` or `--runner`.
#[derive(Parser)]
#[command(name = "alyvix-server", version, about = "Alyvix Server: the Alyvix Orchestrator and the Alyvix Web Server")]
#[command(group(ArgGroup::new("mode").args([
    "orchestrator", "webserver", "client_rdp", "rdp_sessions", "license_request", "import_license", "migrate_legacy",
    "configure", "setup", "install_service", "uninstall_service", "fix_permissions", "db_tls_init", "new_master_key", "export_secrets",
    "import_secrets", "runner", "install_runner_service", "uninstall_runner_service", "new_runner_token",
])))]
struct Cli {
    /// Run the Alyvix Orchestrator in this terminal (LocalSystem / root: an elevated prompt or sudo).
    #[arg(long)]
    orchestrator: bool,
    /// Run the Alyvix Web Server in this terminal (only from an elevated prompt or sudo).
    #[arg(long)]
    webserver: bool,
    /// Run a runner of the new test cases in this terminal: it executes the runs that the
    /// orchestrator of a server gives it. Its settings are in `runner.json`.
    #[arg(long)]
    runner: bool,
    /// Open one headless RDP connection and keep it until Ctrl+C.
    #[arg(long, alias = "client_rdp")]
    client_rdp: bool,
    /// Print the desktop sessions of this machine, as the orchestrator sees them.
    #[arg(long, alias = "rdp_sessions")]
    rdp_sessions: bool,
    /// Print the license request of this machine.
    #[arg(long, alias = "license_request")]
    license_request: bool,
    /// Validate a license file and install it.
    #[arg(long, alias = "import_license", value_name = "FILE")]
    import_license: Option<PathBuf>,
    /// Copy the database of the Python version into the service database.
    #[arg(long, alias = "migrate_legacy")]
    migrate_legacy: bool,
    /// With --migrate-legacy: only report what would be copied.
    #[arg(long, alias = "dry_run", requires = "migrate_legacy")]
    dry_run: bool,
    /// With --migrate-legacy: overwrite a service database that already contains data.
    #[arg(long, requires = "migrate_legacy")]
    force: bool,
    /// Set values of config.json, each as KEY=VALUE with the dotted name of the member (for example
    /// server.database.host=db.example). KEY= takes the member away, so that the server uses its
    /// default; the keys that are not given and the other members are kept.
    /// A single - reads the KEY=VALUE lines from the standard input, one per line.
    #[arg(long, value_name = "KEY=VALUE", num_args = 1..)]
    configure: Option<Vec<String>>,
    /// Ask the values of --configure one by one in this console, then write them.
    #[arg(long)]
    setup: bool,
    /// Windows: install the two services, and remove the services of the previous versions (the
    /// old Alyvix Service with its task alyvix_check_service included).
    #[arg(long)]
    install_service: bool,
    /// Windows: remove the two services. The values kept for the installer in the registry stay.
    #[arg(long)]
    uninstall_service: bool,
    /// Windows: install the service of a runner, with the settings of `runner.json`.
    #[arg(long)]
    install_runner_service: bool,
    /// Windows: remove the service of a runner. Its folders are kept.
    #[arg(long)]
    uninstall_runner_service: bool,
    /// Write a new enrolment token for a runner into FILE (a new or empty file), and print the
    /// line "token_sha256" to put into the entry of the runner in runners.json on the server.
    /// Run it on the machine of the runner: only the hash travels to the server.
    #[arg(long, value_name = "FILE")]
    new_runner_token: Option<PathBuf>,
    /// Apply again the permissions of every file and folder of Alyvix.
    #[arg(long)]
    fix_permissions: bool,
    /// Create the certificates to turn TLS on in a local PostgreSQL, in DIR.
    #[arg(long, value_name = "DIR")]
    db_tls_init: Option<PathBuf>,
    /// Encrypt every secret again with a new master key (the orchestrator must be stopped).
    #[arg(long)]
    new_master_key: bool,
    /// Write every secret into FILE, encrypted with a passphrase, for disaster recovery.
    #[arg(long, value_name = "FILE")]
    export_secrets: Option<PathBuf>,
    /// Read the secrets of an export FILE into this machine (the orchestrator must be stopped).
    #[arg(long, value_name = "FILE")]
    import_secrets: Option<PathBuf>,
    /// HTTPS port of the web server, instead of `server.port` of config.json.
    #[arg(long)]
    port: Option<u16>,
    /// Database name, instead of `server.database.name` of config.json.
    #[arg(long)]
    database: Option<String>,
    #[command(flatten)]
    rdp: RdpArgs,
}

/// Options of --client-rdp.
#[derive(Args)]
struct RdpArgs {
    /// Account of the RDP session (with --client-rdp).
    #[arg(long)]
    username: Option<String>,
    /// Domain of the account; empty for a local account.
    #[arg(long, default_value = "")]
    domain: String,
    /// Read from standard input when missing, so that it does not show in the process list.
    #[arg(long)]
    password: Option<String>,
    /// RDP server, optionally with `:port`.
    #[arg(long, default_value = LOCAL_HOST)]
    host: String,
    /// Desktop width in pixels.
    #[arg(long, default_value_t = 1280)]
    width: u16,
    /// Desktop height in pixels.
    #[arg(long, default_value_t = 800)]
    height: u16,
    /// Desktop scale factor in percent (100-500).
    #[arg(long, alias = "scaling_factor", default_value_t = 100)]
    scaling_factor: u32,
    /// Show the session in a window, with keyboard and mouse.
    #[arg(long)]
    show: bool,
    /// With --show, where the system key combinations (Alt+Tab, Win, ...) go: 1 to the session,
    /// 0 to the local desktop. Same values as `keyboardhook` in an .rdp file.
    #[arg(long, alias = "keyboard_hook", default_value = "1", value_parser = ["0", "1"])]
    keyboard_hook: String,
    /// Close the connection after this many seconds (for memory tools, which need a normal exit).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    duration: Option<u64>,
}

fn main() -> ExitCode {
    // Several dependencies bring a rustls crypto provider: pick one for every mode (services, RDP
    // client, ...). An error only means that a provider is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    platform::harden_dll_search();

    let cli = Cli::parse();
    let is_service = !(cli.orchestrator
        || cli.webserver
        || cli.runner
        || cli.client_rdp
        || cli.rdp_sessions
        || cli.license_request
        || cli.import_license.is_some()
        || cli.migrate_legacy
        || cli.configure.is_some()
        || cli.setup
        || cli.install_service
        || cli.uninstall_service
        || cli.install_runner_service
        || cli.uninstall_runner_service
        || cli.new_runner_token.is_some()
        || cli.fix_permissions
        || cli.db_tls_init.is_some()
        || cli.new_master_key
        || cli.export_secrets.is_some()
        || cli.import_secrets.is_some());
    if is_service {
        #[cfg(windows)]
        return service::windows::run();
        #[cfg(unix)]
        {
            eprintln!("Choose a mode: --orchestrator, --webserver or --runner (see --help).");
            return ExitCode::FAILURE;
        }
    }
    if cli.client_rdp {
        // Not inside the async runtime: the window needs the main thread.
        return report(client_rdp(cli.rdp));
    }
    if let Some(arguments) = &cli.configure {
        return report(setup::configure(arguments));
    }
    if cli.setup {
        return report(setup::setup());
    }
    run_async(dispatch(cli))
}

fn report(result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_async(job: impl Future<Output = Result<()>>) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    report(runtime.block_on(job))
}

/// A token cancelled by Ctrl+C, SIGTERM or the Windows console close events.
pub fn shutdown_on_signal() -> CancellationToken {
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        cancel.cancel();
    });
    token
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!("Unable to listen for Ctrl+C: {err}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!("Unable to listen for SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(windows)]
    let terminate = async {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        match (ctrl_break(), ctrl_close(), ctrl_shutdown()) {
            (Ok(mut ctrl_break), Ok(mut ctrl_close), Ok(mut ctrl_shutdown)) => {
                tokio::select! {
                    _ = ctrl_break.recv() => {}
                    _ = ctrl_close.recv() => {}
                    _ = ctrl_shutdown.recv() => {}
                }
            }
            _ => {
                tracing::error!("Unable to listen for the console events");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// systemd readiness, when started by a `Type=notify` unit.
fn ready_notification() -> Option<Box<dyn FnOnce() + Send>> {
    #[cfg(unix)]
    return Some(Box::new(|| service::systemd::notify("READY=1")));
    #[cfg(not(unix))]
    return None;
}

async fn dispatch(cli: Cli) -> Result<()> {
    let overrides = Overrides {
        port: cli.port,
        database: cli.database,
    };
    if cli.orchestrator {
        orchestrator::run(overrides, ready_notification(), shutdown_on_signal()).await
    } else if cli.webserver {
        commands::require_web_server_account()?;
        webserver::run(overrides, ready_notification(), shutdown_on_signal()).await
    } else if cli.runner {
        runner().await
    } else if cli.rdp_sessions {
        rdp_sessions().await
    } else if cli.license_request {
        commands::license_request().await
    } else if let Some(file) = cli.import_license {
        commands::import_license(file).await
    } else if cli.migrate_legacy {
        commands::migrate_legacy(&overrides, db::legacy::MigrateOptions { dry_run: cli.dry_run, force: cli.force }).await
    } else if cli.install_service {
        commands::install_services()
    } else if cli.uninstall_service {
        commands::uninstall_services()
    } else if cli.install_runner_service {
        commands::install_runner_service()
    } else if cli.uninstall_runner_service {
        commands::uninstall_runner_service()
    } else if let Some(file) = cli.new_runner_token {
        commands::new_runner_token(&file)
    } else if cli.fix_permissions {
        commands::fix_permissions()
    } else if let Some(dir) = cli.db_tls_init {
        db::tls_init::run(&dir)
    } else if cli.new_master_key {
        commands::new_master_key(&overrides).await
    } else if let Some(file) = cli.export_secrets {
        commands::export_secrets(&file)
    } else if let Some(file) = cli.import_secrets {
        commands::import_secrets(&overrides, &file).await
    } else {
        unreachable!("the mode was checked in main")
    }
}

async fn runner() -> Result<()> {
    logging::init_console();
    // The code of the test cases runs as the account of the runner.
    #[cfg(unix)]
    if platform::identity::current_process_is_admin() {
        anyhow::bail!(
            "The runner does not start as root: the code of every test case would run as root too. Start it as the account of the runner, for example: runuser -u alyvix-runner -- alyvix-server --runner (the service alyvix-runner and the runner container do so by themselves)."
        );
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        let file = platform::Paths::resolve()?.runner_settings_file();
        alpha::runner::run(alpha::runner::RunnerSettings::load(&file)?, shutdown_on_signal()).await
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    anyhow::bail!("The runner role is not available on this system yet.")
}

fn client_rdp(args: RdpArgs) -> Result<()> {
    logging::init_console();
    let username = args.username.context("--client-rdp needs --username")?;
    let password = match args.password {
        Some(password) => password,
        None => {
            eprint!("Password: ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).context("cannot read the password")?;
            line.trim_end_matches(['\r', '\n']).to_owned()
        }
    };
    let target = RdpTarget {
        host: args.host,
        domain: args.domain,
        username,
        password,
        width: args.width,
        height: args.height,
        scaling_factor: args.scaling_factor,
    };
    let duration = args.duration.map(Duration::from_secs);
    println!("Connecting to {} as {}. Ctrl+C disconnects.", target.host, target.account());
    if args.show {
        let keyboard_hook =
            KeyboardHookMode::parse(&args.keyboard_hook).context("--keyboard-hook must be 0 or 1")?;
        return viewer::run(&target, keyboard_hook, duration);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async {
        let mut connection = RdpConnection::start(&target)?;
        let shutdown = shutdown_on_signal();
        let ended = tokio::select! {
            () = shutdown.cancelled() => false,
            () = connection.wait() => true,
            () = tokio::time::sleep(duration.unwrap_or(Duration::MAX)) => false,
        };
        if ended {
            println!("The connection ended.");
        } else {
            println!("Disconnecting...");
            connection.close().await;
        }
        Ok(())
    })
}

async fn rdp_sessions() -> Result<()> {
    let sessions = tokio::task::spawn_blocking(desktop::list_sessions).await??;
    if sessions.is_empty() {
        println!("No desktop session with a user.");
    }
    for session in sessions {
        println!(
            "id {:>6} | {:?} | {}",
            session.id,
            session.state,
            if session.domain.is_empty() { session.username } else { format!("{}\\{}", session.domain, session.username) }
        );
    }
    Ok(())
}

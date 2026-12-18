//! Pockets CLI & local web dashboard daemon (macOS and Linux).

#[cfg(not(unix))]
compile_error!(
    "Pockets supports macOS and Linux. On Windows, run Pockets inside WSL2 using the Linux installer."
);

mod rpc;
mod server;
mod service;
mod uninstall;

use std::path::PathBuf;

use pockets_core::{
    creation, development_commands, fs_browser, github_install, project_lifecycle,
    runtime::RuntimeState, tailscale, AppContext,
};

struct Cli {
    data_dir: Option<PathBuf>,
    command: Option<Commands>,
}

#[derive(Debug, Clone)]
struct ServerFlags {
    port: u16,
    no_bootstrap: bool,
    dev_origin: Option<String>,
    public_url: Option<String>,
    /// `Some(true)` for `--tailscale`, `Some(false)` for `--no-tailscale`, `None` for auto.
    tailscale: Option<bool>,
}

enum Commands {
    Help,
    Version,
    Open(ServerFlags),
    Serve(ServerFlags),
    Doctor {
        bootstrap: bool,
        json: bool,
    },
    List {
        json: bool,
    },
    Validate {
        path: PathBuf,
        json: bool,
    },
    New {
        name: String,
        parent: Option<PathBuf>,
        folder: Option<String>,
    },
    Link {
        path: PathBuf,
        id: Option<String>,
    },
    Init {
        path: PathBuf,
        name: Option<String>,
        id: Option<String>,
    },
    Add {
        source: String,
        branch: Option<String>,
    },
    Start {
        id: Option<String>,
    },
    Stop {
        id: Option<String>,
    },
    Status {
        id: Option<String>,
        json: bool,
    },
    Logs {
        id: Option<String>,
        preview: bool,
        tail: Option<u32>,
        json: bool,
    },
    Service {
        action: ServiceAction,
        flags: ServerFlags,
    },
    Tailscale {
        action: TailscaleAction,
        port: u16,
    },
    Url {
        rotate: bool,
        origin: Option<String>,
    },
    Auth {
        action: AuthAction,
    },
    Uninstall(uninstall::UninstallFlags),
}

enum AuthAction {
    Rotate,
}

enum ServiceAction {
    Print,
    Install,
    Uninstall,
}

enum TailscaleAction {
    Status,
    On,
    Off,
}

const HELP_TEXT: &str = "\
Pockets: Local-first home for personal self-hosted web apps.

Usage:
  pockets [OPTIONS] [COMMAND]

Commands:
  open [--port PORT] [--tailscale|--no-tailscale] [--public-url URL] [--no-bootstrap]
                                          Start daemon (if needed) and open dashboard (default)
  serve [--port PORT] [--tailscale|--no-tailscale] [--public-url URL] [--dev-origin URL] [--no-bootstrap]
                                          Run local web dashboard daemon in foreground
  tailscale [on|off|status] [--port PORT] Manage private Tailscale HTTPS access for the dashboard
  doctor [--bootstrap] [--json]           Check Podman, Tailscale, and local environment health
  list [--json]                           List registered Pockets
  validate [PATH] [--json]                Validate pocket.yaml, Containerfile, and folder hygiene (default: .)
  new <NAME> [--parent DIR] [--folder SLUG]
                                          Create a new Pocket starter folder and register it
  link [PATH] [--id ID]                   Link an existing Pocket folder (default: .)
  init [PATH] [--name NAME] [--id SLUG]   Pocketize an existing project folder in place and link it
  add <OWNER/REPO | GITHUB_URL>           Clone & register a Pocket from GitHub
  start [ID]                              Start an installed Pocket (defaults to linked folder)
  stop [ID]                               Stop a running Pocket (defaults to linked folder)
  status [ID] [--json]                    Show status for an installed Pocket (defaults to linked folder)
  logs [ID] [--preview] [--tail N] [--json]
                                          Show recent logs for an installed or preview Pocket
  service [install|uninstall|print] [--port PORT] [--tailscale|--no-tailscale] [--public-url URL]
                                          Install/uninstall/print background service (launchd/systemd)
  url [--rotate] [--origin URL]           Print a one-time sign-in link for another browser (--rotate revokes existing sessions)
  auth rotate                             Rotate the session key and revoke all existing browser sessions
  uninstall [--yes] [--remove-data|--keep-data] [--uninstall-podman|--keep-podman]
                                          Uninstall Pockets (and optionally its data & Podman)

Global options:
  --data-dir <DIR>                        Override Pockets data directory (or POCKETS_DATA_DIR)
  -h, --help                              Show this help
  -V, --version                           Show version
";

fn parse_cli(raw: &[String]) -> Result<Cli, String> {
    let mut data_dir = std::env::var_os("POCKETS_DATA_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let mut rest = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let arg = &raw[i];
        if arg == "--data-dir" {
            let val = raw.get(i + 1).ok_or("Missing value for --data-dir")?;
            if val.trim().is_empty() {
                return Err("Value for --data-dir cannot be empty.".to_owned());
            }
            data_dir = Some(PathBuf::from(val));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            if val.trim().is_empty() {
                return Err("Value for --data-dir cannot be empty.".to_owned());
            }
            data_dir = Some(PathBuf::from(val));
            i += 1;
        } else {
            rest.push(arg.clone());
            i += 1;
        }
    }

    if rest.is_empty() {
        return Ok(Cli {
            data_dir,
            command: None,
        });
    }

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Cli {
            data_dir,
            command: Some(Commands::Help),
        });
    }
    if rest[0] == "-V" || rest[0] == "--version" {
        return Ok(Cli {
            data_dir,
            command: Some(Commands::Version),
        });
    }

    let sub = rest[0].as_str();
    let args = &rest[1..];
    let command = match sub {
        "open" => Commands::Open(parse_server_flags(args)?),
        "serve" => Commands::Serve(parse_server_flags(args)?),
        "doctor" => {
            let mut bootstrap = false;
            let mut json = false;
            for arg in args {
                match arg.as_str() {
                    "--bootstrap" => bootstrap = true,
                    "--json" => json = true,
                    other => return Err(format!("Unknown option for doctor: {other}")),
                }
            }
            Commands::Doctor { bootstrap, json }
        }
        "list" => {
            let mut json = false;
            for arg in args {
                if arg == "--json" {
                    json = true;
                } else {
                    return Err(format!("Unknown option for list: {arg}"));
                }
            }
            Commands::List { json }
        }
        "validate" => {
            let mut path = PathBuf::from(".");
            let mut has_path = false;
            let mut json = false;
            for arg in args {
                if arg == "--json" {
                    json = true;
                } else if arg.starts_with('-') {
                    return Err(format!("Unknown option for validate: {arg}"));
                } else if has_path {
                    return Err(format!("Unexpected argument: {arg}"));
                } else {
                    path = PathBuf::from(arg);
                    has_path = true;
                }
            }
            Commands::Validate { path, json }
        }
        "new" => {
            let mut name = None;
            let mut parent = None;
            let mut folder = None;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--parent" => {
                        parent = Some(PathBuf::from(
                            args.get(idx + 1).ok_or("Missing value for --parent")?,
                        ));
                        idx += 2;
                    }
                    "--folder" => {
                        folder = Some(
                            args.get(idx + 1)
                                .ok_or("Missing value for --folder")?
                                .clone(),
                        );
                        idx += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown option for new: {other}"));
                    }
                    positional => {
                        if name.is_some() {
                            return Err(format!("Unexpected argument: {positional}"));
                        }
                        name = Some(positional.to_owned());
                        idx += 1;
                    }
                }
            }
            Commands::New {
                name: name.ok_or("Usage: pockets new <NAME> [--parent DIR] [--folder SLUG]")?,
                parent,
                folder,
            }
        }
        "link" => {
            let mut path = PathBuf::from(".");
            let mut has_path = false;
            let mut id = None;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--id" => {
                        id = Some(args.get(idx + 1).ok_or("Missing value for --id")?.clone());
                        idx += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown option for link: {other}"));
                    }
                    positional => {
                        if has_path {
                            return Err(format!("Unexpected argument: {positional}"));
                        }
                        path = PathBuf::from(positional);
                        has_path = true;
                        idx += 1;
                    }
                }
            }
            Commands::Link { path, id }
        }
        "init" => {
            let mut path = PathBuf::from(".");
            let mut has_path = false;
            let mut name = None;
            let mut id = None;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--name" => {
                        name = Some(args.get(idx + 1).ok_or("Missing value for --name")?.clone());
                        idx += 2;
                    }
                    "--id" => {
                        id = Some(args.get(idx + 1).ok_or("Missing value for --id")?.clone());
                        idx += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown option for init: {other}"));
                    }
                    positional => {
                        if has_path {
                            return Err(format!("Unexpected argument: {positional}"));
                        }
                        path = PathBuf::from(positional);
                        has_path = true;
                        idx += 1;
                    }
                }
            }
            Commands::Init { path, name, id }
        }
        "add" => {
            let mut source = None;
            let mut branch = None;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--branch" | "-b" => {
                        branch = Some(
                            args.get(idx + 1)
                                .ok_or("Missing value for --branch")?
                                .clone(),
                        );
                        idx += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown option for add: {other}"));
                    }
                    positional => {
                        if source.is_some() {
                            return Err(format!("Unexpected argument: {positional}"));
                        }
                        source = Some(positional.to_owned());
                        idx += 1;
                    }
                }
            }
            Commands::Add {
                source: source.ok_or(
                    "Usage: pockets add <OWNER/REPO[@BRANCH] | https://github.com/OWNER/REPO> [--branch BRANCH]",
                )?,
                branch,
            }
        }
        "start" => {
            let mut id = None;
            for arg in args {
                if arg.starts_with('-') {
                    return Err(format!("Unknown option for start: {arg}"));
                } else if id.is_some() {
                    return Err(format!("Unexpected argument: {arg}"));
                } else {
                    id = Some(arg.clone());
                }
            }
            Commands::Start { id }
        }
        "stop" => {
            let mut id = None;
            for arg in args {
                if arg.starts_with('-') {
                    return Err(format!("Unknown option for stop: {arg}"));
                } else if id.is_some() {
                    return Err(format!("Unexpected argument: {arg}"));
                } else {
                    id = Some(arg.clone());
                }
            }
            Commands::Stop { id }
        }
        "status" => {
            let mut id = None;
            let mut json = false;
            for arg in args {
                if arg == "--json" {
                    json = true;
                } else if arg.starts_with('-') {
                    return Err(format!("Unknown option for status: {arg}"));
                } else if id.is_some() {
                    return Err(format!("Unexpected argument: {arg}"));
                } else {
                    id = Some(arg.clone());
                }
            }
            Commands::Status { id, json }
        }
        "logs" => {
            let mut id = None;
            let mut preview = false;
            let mut tail = None;
            let mut json = false;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--preview" => {
                        preview = true;
                        idx += 1;
                    }
                    "--json" => {
                        json = true;
                        idx += 1;
                    }
                    "--tail" => {
                        let raw = args.get(idx + 1).ok_or("Missing value for --tail")?;
                        let parsed = raw
                            .parse::<u32>()
                            .map_err(|_| format!("Invalid --tail value '{raw}'"))?;
                        tail = Some(parsed);
                        idx += 2;
                    }
                    other => {
                        if let Some(raw) = other.strip_prefix("--tail=") {
                            let parsed = raw
                                .parse::<u32>()
                                .map_err(|_| format!("Invalid --tail value '{raw}'"))?;
                            tail = Some(parsed);
                            idx += 1;
                        } else if other.starts_with('-') {
                            return Err(format!("Unknown option for logs: {other}"));
                        } else if id.is_some() {
                            return Err(format!("Unexpected argument: {other}"));
                        } else {
                            id = Some(other.to_owned());
                            idx += 1;
                        }
                    }
                }
            }
            Commands::Logs {
                id,
                preview,
                tail,
                json,
            }
        }
        "service" => {
            let (action, rest_args) = match args.first().map(String::as_str) {
                Some("install") => (ServiceAction::Install, &args[1..]),
                Some("uninstall") => (ServiceAction::Uninstall, &args[1..]),
                Some("print") => (ServiceAction::Print, &args[1..]),
                _ => (ServiceAction::Print, args),
            };
            let flags = parse_server_flags(rest_args)?;
            Commands::Service { action, flags }
        }
        "tailscale" => {
            let (action, rest_args) = match args.first().map(String::as_str) {
                Some("on") | Some("enable") => (TailscaleAction::On, &args[1..]),
                Some("off") | Some("disable") => (TailscaleAction::Off, &args[1..]),
                Some("status") => (TailscaleAction::Status, &args[1..]),
                None => (TailscaleAction::Status, args),
                Some(flag) if flag.starts_with('-') => (TailscaleAction::Status, args),
                Some(other) => {
                    return Err(format!(
                        "Unknown tailscale action '{other}'. Use `pockets tailscale [on|off|status]`."
                    ));
                }
            };
            let flags = parse_server_flags(rest_args)?;
            Commands::Tailscale {
                action,
                port: flags.port,
            }
        }
        "url" => {
            let mut rotate = false;
            let mut origin = None;
            let mut idx = 0;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--rotate" => {
                        rotate = true;
                        idx += 1;
                    }
                    "--origin" => {
                        origin = Some(
                            args.get(idx + 1)
                                .ok_or("Missing value for --origin")?
                                .clone(),
                        );
                        idx += 2;
                    }
                    other => {
                        if let Some(val) = other.strip_prefix("--origin=") {
                            origin = Some(val.to_owned());
                            idx += 1;
                        } else {
                            return Err(format!("Unknown option for url: {other}"));
                        }
                    }
                }
            }
            Commands::Url { rotate, origin }
        }
        "auth" => match args.first().map(String::as_str) {
            Some("rotate") if args.len() == 1 => Commands::Auth {
                action: AuthAction::Rotate,
            },
            Some("rotate") => {
                return Err(format!("Unknown option for auth rotate: {}", args[1]));
            }
            Some(other) => {
                return Err(format!(
                    "Unknown auth action '{other}'. Use `pockets auth rotate`."
                ));
            }
            None => return Err("Usage: pockets auth rotate".to_owned()),
        },
        "uninstall" => Commands::Uninstall(uninstall::parse_uninstall_flags(args)?),
        other => return Err(format!("Unknown command '{other}'. Run `pockets --help`.")),
    };

    Ok(Cli {
        data_dir,
        command: Some(command),
    })
}

fn default_server_flags() -> ServerFlags {
    let public_url = std::env::var("POCKETS_PUBLIC_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let tailscale = std::env::var("POCKETS_TAILSCALE_DASHBOARD")
        .ok()
        .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        });
    ServerFlags {
        port: server::DEFAULT_PORT,
        no_bootstrap: false,
        dev_origin: None,
        public_url,
        tailscale,
    }
}

fn parse_server_flags(args: &[String]) -> Result<ServerFlags, String> {
    let mut flags = default_server_flags();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--port" => {
                let raw = args.get(idx + 1).ok_or("Missing value for --port")?;
                flags.port = raw
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port '{raw}'"))?;
                idx += 2;
            }
            "--no-bootstrap" => {
                flags.no_bootstrap = true;
                idx += 1;
            }
            "--dev-origin" => {
                flags.dev_origin = Some(
                    args.get(idx + 1)
                        .ok_or("Missing value for --dev-origin")?
                        .clone(),
                );
                idx += 2;
            }
            "--public-url" => {
                flags.public_url = Some(
                    args.get(idx + 1)
                        .ok_or("Missing value for --public-url")?
                        .clone(),
                );
                idx += 2;
            }
            "--tailscale" => {
                flags.tailscale = Some(true);
                idx += 1;
            }
            "--no-tailscale" => {
                flags.tailscale = Some(false);
                idx += 1;
            }
            other => return Err(format!("Unknown option: {other}")),
        }
    }
    Ok(flags)
}

const TOKIO_WORKER_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(TOKIO_WORKER_STACK_SIZE_BYTES)
        .build()
        .unwrap_or_else(|err| {
            eprintln!("error: Could not initialize async runtime: {err}");
            std::process::exit(1);
        });
    runtime.block_on(async_main());
}

async fn async_main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli(&raw_args) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    if matches!(cli.command, Some(Commands::Help)) {
        print!("{HELP_TEXT}");
        return;
    }
    if matches!(cli.command, Some(Commands::Version)) {
        println!("pockets {}", pockets_core::APP_VERSION);
        return;
    }

    let explicit_data_dir = cli.data_dir.clone();
    let ctx = match cli.data_dir {
        Some(dir) => AppContext::new(dir),
        None => match AppContext::from_default_data_dir() {
            Ok(ctx) => ctx,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        },
    };

    let result = match cli.command {
        None => run_open(ctx, default_server_flags()).await,
        Some(Commands::Help | Commands::Version) => Ok(()),
        Some(Commands::Open(flags)) => run_open(ctx, flags).await,
        Some(Commands::Serve(flags)) => run_serve(ctx, flags).await,
        Some(Commands::Doctor { bootstrap, json }) => run_doctor(ctx, bootstrap, json).await,
        Some(Commands::List { json }) => run_list(ctx, json).await,
        Some(Commands::Validate { path, json }) => run_validate(path, json),
        Some(Commands::New {
            name,
            parent,
            folder,
        }) => run_new(ctx, name, parent, folder).await,
        Some(Commands::Link { path, id }) => run_link(ctx, path, id).await,
        Some(Commands::Init { path, name, id }) => run_init(ctx, path, name, id).await,
        Some(Commands::Add { source, branch }) => run_add(ctx, source, branch).await,
        Some(Commands::Start { id }) => run_start(ctx, id).await,
        Some(Commands::Stop { id }) => run_stop(ctx, id).await,
        Some(Commands::Status { id, json }) => run_status(ctx, id, json).await,
        Some(Commands::Logs {
            id,
            preview,
            tail,
            json,
        }) => run_logs(ctx, id, preview, tail, json).await,
        Some(Commands::Service { action, flags }) => {
            run_service(ctx, action, flags, explicit_data_dir).await
        }
        Some(Commands::Tailscale { action, port }) => {
            run_tailscale(ctx, action, port, explicit_data_dir).await
        }
        Some(Commands::Url { rotate, origin }) => run_url(ctx, rotate, origin).await,
        Some(Commands::Auth { action }) => run_auth(ctx, action).await,
        Some(Commands::Uninstall(flags)) => uninstall::run_uninstall(ctx, flags).await,
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn is_headless_session() -> bool {
    let has_ssh = std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_CLIENT").is_some_and(|v| !v.is_empty());
    #[cfg(target_os = "macos")]
    {
        has_ssh
    }
    #[cfg(not(target_os = "macos"))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        has_ssh || !has_display
    }
}

fn should_enable_tailscale_dashboard(flags: &ServerFlags, headless: bool) -> bool {
    match flags.tailscale {
        Some(explicit) => explicit,
        None => headless && tailscale::find_tailscale().is_some(),
    }
}

fn ssh_target_hint() -> String {
    let user = std::env::var("USER")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "user".to_owned());
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "<vm-host>".to_owned());
    format!("{user}@{host}")
}

async fn print_and_maybe_open_dashboard(
    port: u16,
    local_bootstrap: Option<&str>,
    remote: Option<(&str, Option<&str>)>,
    headless: bool,
    open_browser: bool,
) {
    let local_dash = server::dashboard_url(port);

    if let Some((remote_base, remote_bootstrap)) = remote {
        let remote_bookmark = server::dashboard_url_for(remote_base);
        println!("Pockets dashboard (remote / Tailscale):");
        if let Some(sign_in) = remote_bootstrap {
            println!("  Sign-in URL (open once): {sign_in}");
        } else {
            println!("  Run `pockets url` once the daemon is up for a one-time sign-in URL.");
        }
        println!("  Dashboard bookmark:      {remote_bookmark}");
        if !headless {
            println!("Local URL:                 {local_dash}");
            if let Some(local_sign_in) = local_bootstrap {
                if open_browser {
                    match pockets_core::open_in_browser(local_sign_in).await {
                        Ok(()) => {
                            println!(
                                "Opening local dashboard in default browser… (run `pockets url` to sign in from another browser)"
                            );
                        }
                        Err(err) => {
                            println!("Could not open default browser automatically ({err})");
                            println!("Local sign-in URL (open once): {local_sign_in}");
                        }
                    }
                } else {
                    println!("Local sign-in URL (open once): {local_sign_in}");
                }
            }
        }
        return;
    }

    if headless {
        let target = ssh_target_hint();
        println!("Pockets is running on 127.0.0.1:{port} (headless / SSH session detected).");
        println!("To open from your laptop over SSH:");
        println!("  ssh -N -L {port}:127.0.0.1:{port} {target}");
        if let Some(local_sign_in) = local_bootstrap {
            println!("Then open once in your browser:");
            println!("  {local_sign_in}");
        } else {
            println!("Then run `pockets url` to mint a one-time sign-in link.");
        }
        println!(
            "Tip: For direct HTTPS access from any device (no SSH tunnel needed), \
             install Tailscale (`sudo tailscale up --operator=$USER`) and run `pockets tailscale on`."
        );
        return;
    }

    println!("Pockets dashboard running at {local_dash}");
    if let Some(local_sign_in) = local_bootstrap {
        if open_browser {
            match pockets_core::open_in_browser(local_sign_in).await {
                Ok(()) => {
                    println!(
                        "Opening in your default browser… (run `pockets url` to sign in from another browser)"
                    );
                }
                Err(err) => {
                    println!("Could not open default browser automatically ({err})");
                    println!("One-time sign-in URL: {local_sign_in}");
                }
            }
        } else {
            println!("One-time sign-in URL: {local_sign_in}");
        }
    } else {
        println!("Run `pockets url` once the daemon is up for a one-time sign-in link.");
    }
}

/// Formats startup log lines for `pockets serve` without ever emitting any
/// session key or bootstrap code to stdout/service logs.
fn format_serve_startup_lines(
    port: u16,
    dev_origin: Option<&str>,
    remote_url: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![format!(
        "Pockets daemon listening on http://127.0.0.1:{port}"
    )];
    if let Some(dev) = dev_origin {
        lines.push(format!(
            "Dev dashboard URL: {}",
            server::dashboard_url_for(dev)
        ));
    }
    lines.push(format!(
        "Local dashboard URL: {}",
        server::dashboard_url(port)
    ));
    if let Some(remote) = remote_url {
        lines.push(format!(
            "Remote dashboard URL: {}",
            server::dashboard_url_for(remote)
        ));
    }
    if let Some(dev) = dev_origin {
        let origin = dev.trim_end_matches('/');
        lines.push(format!(
            "Run `pockets url --origin {origin}` for a one-time dev sign-in link (e.g. for another browser)."
        ));
    } else {
        lines.push(
            "Run `pockets` to open in your default browser, or `pockets url` for a one-time sign-in link for another browser."
                .to_owned(),
        );
    }
    lines
}

async fn maybe_bootstrap_podman(ctx: &AppContext, no_bootstrap: bool) {
    if no_bootstrap {
        return;
    }
    let initial = pockets_core::detect_runtime_for_context(ctx).await;
    if initial.state == RuntimeState::Unavailable {
        eprintln!("Starting local Podman runtime...");
        let after = pockets_core::bootstrap_runtime_for_context(ctx, None)
            .await
            .active
            .to_legacy_report();
        if after.state == RuntimeState::Ready {
            eprintln!("{}", after.message);
            project_lifecycle::reconcile_desired_running(ctx).await;
        } else {
            eprintln!("warning: {}", after.message);
        }
    }
}

async fn run_auth(ctx: AppContext, action: AuthAction) -> Result<(), String> {
    match action {
        AuthAction::Rotate => {
            server::rotate_session_token(&ctx)?;
            println!(
                "Rotated Pockets session key. Existing browser sessions and sign-in links have been revoked."
            );
            println!("Run `pockets open` or `pockets url` to sign in again.");
            Ok(())
        }
    }
}

async fn run_url(ctx: AppContext, rotate: bool, origin: Option<String>) -> Result<(), String> {
    let validated_origin = match origin.as_deref() {
        Some(raw) => Some(server::parse_trusted_origin(raw)?.origin),
        None => None,
    };

    let token = if rotate {
        let rotated = server::rotate_session_token(&ctx)?;
        eprintln!(
            "Rotated Pockets session key. Existing browser sessions and sign-in links have been revoked."
        );
        rotated
    } else {
        server::load_or_create_session_token(&ctx)?
    };

    if let Some(existing) = server::read_daemon_record(&ctx) {
        if server::probe_running_daemon(&existing).await {
            if let Some(custom_origin) = validated_origin.as_deref() {
                let code = server::request_bootstrap_code(existing.port, &token).await?;
                println!("{}", server::bootstrap_code_url_for(custom_origin, &code));
                return Ok(());
            }
            if let Some(remote) = existing.remote_url.as_deref() {
                let remote_code = server::request_bootstrap_code(existing.port, &token).await?;
                println!("{}", server::bootstrap_code_url_for(remote, &remote_code));
                if !is_headless_session() {
                    let local_code = server::request_bootstrap_code(existing.port, &token).await?;
                    println!("{}", server::bootstrap_code_url(existing.port, &local_code));
                }
            } else {
                let code = server::request_bootstrap_code(existing.port, &token).await?;
                println!("{}", server::bootstrap_code_url(existing.port, &code));
                if is_headless_session() {
                    let target = ssh_target_hint();
                    eprintln!(
                        "Tip: SSH session detected. To open Pockets from another device over Tailscale HTTPS, run:\n  \
                         pockets tailscale on\n\
                         Or forward the local port over SSH:\n  \
                         ssh -N -L {0}:127.0.0.1:{0} {target}",
                        existing.port
                    );
                }
            }
            return Ok(());
        }
    }

    if rotate {
        eprintln!(
            "Pockets daemon is not running. Start it with `pockets` or `pockets serve`, then run `pockets url` for a one-time sign-in link."
        );
        return Ok(());
    }

    Err(
        "Pockets daemon is not running. Start it with `pockets` or `pockets serve`, then run `pockets url` for a one-time sign-in link."
            .to_owned(),
    )
}

async fn try_open_existing_daemon(ctx: &AppContext, headless: bool) -> bool {
    if let Some(existing) = server::read_daemon_record(ctx) {
        if server::probe_running_daemon(&existing).await {
            let token = server::load_or_create_session_token(ctx).unwrap_or(existing.token);
            let local_url = match server::request_bootstrap_code(existing.port, &token).await {
                Ok(code) => Some(server::bootstrap_code_url(existing.port, &code)),
                Err(err) => {
                    eprintln!("warning: {err}");
                    None
                }
            };
            let remote_url = match existing.remote_url.as_deref() {
                Some(remote) => {
                    let remote_boot =
                        match server::request_bootstrap_code(existing.port, &token).await {
                            Ok(code) => Some(server::bootstrap_code_url_for(remote, &code)),
                            Err(err) => {
                                eprintln!("warning: {err}");
                                None
                            }
                        };
                    Some((remote, remote_boot))
                }
                None => None,
            };
            print_and_maybe_open_dashboard(
                existing.port,
                local_url.as_deref(),
                remote_url
                    .as_ref()
                    .map(|(base, boot)| (*base, boot.as_deref())),
                headless,
                true,
            )
            .await;
            return true;
        }
    }
    false
}

fn background_service_tip(
    method: &pockets_core::app_update::InstallMethod,
) -> Option<&'static str> {
    use pockets_core::app_update::InstallMethod;
    match method {
        InstallMethod::Homebrew { .. } => {
            Some("Tip: run 'brew services start pockets' to keep the dashboard running in the background.")
        }
        InstallMethod::Binary { .. } => {
            Some("Tip: run 'pockets service install' to keep the dashboard running in the background.")
        }
        InstallMethod::Development => None,
    }
}

async fn run_open(ctx: AppContext, flags: ServerFlags) -> Result<(), String> {
    let headless = is_headless_session();
    if try_open_existing_daemon(&ctx, headless).await {
        return Ok(());
    }

    maybe_bootstrap_podman(&ctx, flags.no_bootstrap).await;

    // A background service (e.g. `brew services start pockets`) may have
    // finished binding while we waited for Podman to start.
    if try_open_existing_daemon(&ctx, headless).await {
        return Ok(());
    }

    let (token, token_from_env) = server::load_or_create_session_token_with_source(&ctx)?;
    let enable_tailscale = should_enable_tailscale_dashboard(&flags, headless);

    let (tx, rx) = tokio::sync::oneshot::channel::<server::DaemonReady>();
    tokio::spawn(async move {
        if let Ok(ready) = rx.await {
            let local_boot = server::bootstrap_code_url(ready.port, &ready.issue_bootstrap_code());
            let remote_boot = ready.remote_url.as_deref().map(|remote| {
                (
                    remote,
                    server::bootstrap_code_url_for(remote, &ready.issue_bootstrap_code()),
                )
            });
            print_and_maybe_open_dashboard(
                ready.port,
                Some(&local_boot),
                remote_boot
                    .as_ref()
                    .map(|(base, boot)| (*base, Some(boot.as_str()))),
                headless,
                true,
            )
            .await;
            println!("Press Ctrl+C to stop the dashboard daemon (installed Pockets keep running).");
            let method = pockets_core::app_update::current_install_method();
            if let Some(tip) = background_service_tip(&method) {
                println!("{tip}");
            }
        }
    });

    let options = server::DaemonOptions {
        port: flags.port,
        dev_origin: flags.dev_origin,
        public_url: flags.public_url,
        enable_tailscale,
        token,
        token_from_env,
    };
    match server::run_daemon(ctx.clone(), options, Some(tx)).await {
        Ok(()) => Ok(()),
        Err(err) => {
            // If another daemon bound the port in the final millisecond, open it
            // cleanly instead of surfacing an `Address already in use` error.
            if try_open_existing_daemon(&ctx, headless).await {
                return Ok(());
            }
            Err(err)
        }
    }
}

async fn run_serve(ctx: AppContext, flags: ServerFlags) -> Result<(), String> {
    let (token, token_from_env) = server::load_or_create_session_token_with_source(&ctx)?;
    let enable_tailscale = flags.tailscale.unwrap_or(false);

    // Start bootstrapping Podman right away in the background (without blocking
    // the loopback listener) so the VM gets a head start before the browser opens.
    let bootstrap_ctx = ctx.clone();
    let no_bootstrap = flags.no_bootstrap;
    tokio::spawn(async move {
        maybe_bootstrap_podman(&bootstrap_ctx, no_bootstrap).await;
    });

    let (tx, rx) = tokio::sync::oneshot::channel::<server::DaemonReady>();
    let print_dev_origin = flags.dev_origin.clone();
    tokio::spawn(async move {
        if let Ok(ready) = rx.await {
            for line in format_serve_startup_lines(
                ready.port,
                print_dev_origin.as_deref(),
                ready.remote_url.as_deref(),
            ) {
                println!("{line}");
            }
        }
    });

    let options = server::DaemonOptions {
        port: flags.port,
        dev_origin: flags.dev_origin,
        public_url: flags.public_url,
        enable_tailscale,
        token,
        token_from_env,
    };
    server::run_daemon(ctx, options, Some(tx)).await
}

async fn run_doctor(ctx: AppContext, bootstrap: bool, json_output: bool) -> Result<(), String> {
    let overview = if bootstrap {
        pockets_core::bootstrap_runtime_for_context(&ctx, None).await
    } else {
        pockets_core::detect_runtime_overview(&ctx).await
    };
    let runtime = overview.active.to_legacy_report();
    let tailscale_report = pockets_core::detect_tailscale(&ctx).await?;
    let linger = service::check_linux_linger().await;
    let daemon = match server::read_daemon_record(&ctx) {
        Some(record) => {
            let alive = server::probe_running_daemon(&record).await;
            Some((record, alive))
        }
        None => None,
    };

    if json_output {
        let payload = serde_json::json!({
            "version": pockets_core::APP_VERSION,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "headless": is_headless_session(),
            "dataDir": ctx.data_dir().display().to_string(),
            "homeDir": fs_browser::user_home_dir().map(|p| p.display().to_string()),
            "runtime": overview,
            "podman": runtime,
            "tailscale": tailscale_report,
            "systemdLinger": linger,
            "daemon": daemon.as_ref().map(|(record, alive)| serde_json::json!({
                "running": alive,
                "port": record.port,
                "pid": record.pid,
                "remoteUrl": if *alive { record.remote_url.clone() } else { None },
            })),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|err| format!("Could not serialize doctor report: {err}"))?
        );
        return Ok(());
    }

    println!("Pockets v{}", pockets_core::APP_VERSION);
    println!("OS: {} ({})", std::env::consts::OS, std::env::consts::ARCH);
    println!(
        "Session: {}",
        if is_headless_session() {
            "headless / SSH"
        } else {
            "desktop"
        }
    );
    println!("Data directory: {}", ctx.data_dir().display());
    if let Some(home) = fs_browser::user_home_dir() {
        println!("Home directory: {}", home.display());
    }

    println!(
        "Default runtime: {} ({:?})",
        overview.default_engine, overview.active.state
    );
    for engine in &overview.engines {
        if engine.state == RuntimeState::Missing && overview.active.state == RuntimeState::Ready {
            println!(
                "  {}: Not installed (optional — using {})",
                engine.engine, overview.default_engine
            );
            continue;
        }
        let provider = engine
            .identity
            .as_ref()
            .map(|id| format!(" [{}]", id.display_provider()))
            .unwrap_or_default();
        println!(
            "  {}: {:?}{} — {}",
            engine.engine, engine.state, provider, engine.message
        );
        if engine.state == RuntimeState::Ready {
            let rootless = match engine.capabilities.rootless {
                Some(true) => "rootless",
                Some(false) => "rootful",
                None => "unknown",
            };
            let mem = engine
                .capabilities
                .memory_bytes
                .map(|b| format!(", {:.1} GiB RAM", b as f64 / (1024.0 * 1024.0 * 1024.0)))
                .unwrap_or_default();
            let cpus = engine
                .capabilities
                .cpu_cores
                .map(|c| format!(", {c} CPUs"))
                .unwrap_or_default();
            println!("    Capabilities: {rootless}{cpus}{mem}");
        }
        for warn in &engine.warnings {
            println!("    Warning: {warn}");
        }
    }
    for warn in &overview.warnings {
        println!("Warning: {warn}");
    }
    println!(
        "Tailscale: {:?} ({}, dns={:?})",
        tailscale_report.state, tailscale_report.message, tailscale_report.dns_name
    );

    if let Some(linger_enabled) = linger {
        if linger_enabled {
            println!("Systemd linger: enabled (daemon & containers survive SSH disconnect)");
        } else {
            let user = std::env::var("USER").unwrap_or_else(|_| "$USER".to_owned());
            println!(
                "Systemd linger: disabled. Run `sudo loginctl enable-linger {user}` so Pockets stays running after SSH disconnect"
            );
        }
    }

    if let Some((record, alive)) = daemon {
        println!(
            "Daemon: {} (port {}, pid {})",
            if alive {
                "running"
            } else {
                "stopped (stale record)"
            },
            record.port,
            record.pid
        );
        if alive {
            if let Some(remote) = record.remote_url.as_deref() {
                println!("Remote dashboard: {remote}");
            }
        }
    } else {
        println!("Daemon: not running");
    }
    Ok(())
}

async fn run_tailscale(
    ctx: AppContext,
    action: TailscaleAction,
    port: u16,
    explicit_data_dir: Option<PathBuf>,
) -> Result<(), String> {
    if port == 0 {
        return Err("Port must be between 1 and 65535 for `pockets tailscale`.".to_owned());
    }
    match action {
        TailscaleAction::Status => {
            let report = pockets_core::detect_tailscale(&ctx).await?;
            println!("Tailscale: {:?} — {}", report.state, report.message);
            if let Some(url) = tailscale::active_port_serve_url(port).await {
                println!("Dashboard route: active ({url})");
            } else {
                println!("Dashboard route: inactive (run `pockets tailscale on` to enable)");
            }
            if let Some(portal) = report.portal_url.as_deref() {
                println!("Pocket launcher: {portal}");
            }
            Ok(())
        }
        TailscaleAction::On => {
            let ts_url = tailscale::enable_port_serve(port).await?;
            server::write_tailscale_dashboard_origin(&ctx, port, &ts_url)?;
            let token = server::load_or_create_session_token(&ctx)?;
            let mut restarted_service = false;
            if let Ok(path) = service::service_file_path() {
                if path.exists() {
                    let preserved_public_url = default_server_flags()
                        .public_url
                        .or_else(service::read_existing_public_url);
                    let config = service::ServiceConfig {
                        port,
                        enable_tailscale: true,
                        public_url: preserved_public_url,
                        data_dir: explicit_data_dir,
                    };
                    let outcome = service::install(&config).await?;
                    restarted_service = true;
                    println!(
                        "Updated and restarted background service at {} with Tailscale enabled.",
                        outcome.path.display()
                    );
                }
            }
            println!("Tailscale dashboard enabled:");
            let mut sign_in_url = None;
            let mut running_port = None;
            let attempts = if restarted_service { 10 } else { 1 };
            for _ in 0..attempts {
                if let Some(existing) = server::read_daemon_record(&ctx) {
                    if server::probe_running_daemon(&existing).await {
                        running_port = Some(existing.port);
                        break;
                    }
                }
                if restarted_service {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
            if let Some(daemon_port) = running_port {
                if !restarted_service {
                    if let Err(err) =
                        server::notify_tailscale_change(daemon_port, &token, Some(&ts_url)).await
                    {
                        eprintln!("warning: {err}");
                    }
                }
                if let Ok(code) = server::request_bootstrap_code(daemon_port, &token).await {
                    sign_in_url = Some(server::bootstrap_code_url_for(&ts_url, &code));
                }
            }
            if let Some(url) = sign_in_url {
                println!("  Sign-in URL (open once): {url}");
            } else {
                println!("  Sign-in URL:             Run `pockets url` once the daemon is running");
            }
            println!("  Dashboard bookmark:      {ts_url}/");
            Ok(())
        }
        TailscaleAction::Off => {
            tailscale::disable_port_serve(port).await?;
            server::clear_tailscale_dashboard_origin(&ctx);
            let mut restarted_service = false;
            if let Ok(path) = service::service_file_path() {
                if path.exists() {
                    let preserved_public_url = default_server_flags()
                        .public_url
                        .or_else(service::read_existing_public_url);
                    let config = service::ServiceConfig {
                        port,
                        enable_tailscale: false,
                        public_url: preserved_public_url,
                        data_dir: explicit_data_dir,
                    };
                    let outcome = service::install(&config).await?;
                    restarted_service = true;
                    println!(
                        "Updated and restarted background service at {} (loopback only).",
                        outcome.path.display()
                    );
                }
            }
            if !restarted_service {
                if let (Ok(token), Some(existing)) = (
                    server::load_or_create_session_token(&ctx),
                    server::read_daemon_record(&ctx),
                ) {
                    if server::probe_running_daemon(&existing).await {
                        if let Err(err) =
                            server::notify_tailscale_change(existing.port, &token, None).await
                        {
                            eprintln!("warning: {err}");
                        }
                    }
                }
            }
            println!("Disabled Tailscale HTTPS access for the Pockets dashboard.");
            Ok(())
        }
    }
}

async fn run_list(ctx: AppContext, json_output: bool) -> Result<(), String> {
    let projects = creation::list_projects(&ctx).await?;
    if json_output {
        let store = ctx.store();
        let rows: Vec<serde_json::Value> = projects
            .into_iter()
            .map(|item| {
                let linked_folder =
                    pockets_core::development::linked_folder(&store, &item.project.id)
                        .ok()
                        .flatten()
                        .map(|p| p.display().to_string());
                serde_json::json!({
                    "id": item.project.id,
                    "manifestId": item.project.manifest.metadata.id,
                    "name": item.project.manifest.metadata.name,
                    "version": item.project.manifest.metadata.version,
                    "phase": item.project.phase,
                    "networkMode": item.project.network_mode,
                    "desiredRunning": item.project.desired_running,
                    "hasPendingChanges": item.project.has_pending_changes(),
                    "unsyncedChanges": item.unsynced_changes,
                    "readyToBuild": item.ready_to_build,
                    "buildBlockers": item.build_blockers,
                    "linked": item.development_linked,
                    "linkedFolder": linked_folder,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows)
                .map_err(|err| format!("Could not serialize project list: {err}"))?
        );
        return Ok(());
    }
    if projects.is_empty() {
        println!("No Pockets registered yet. Run `pockets new <name>` or `pockets link .`.");
        return Ok(());
    }
    for item in projects {
        println!(
            "{}\t{}\t{:?}\tlinked={}",
            item.project.id,
            item.project.manifest.metadata.name,
            item.project.phase,
            item.development_linked
        );
    }
    Ok(())
}

fn run_validate(path: PathBuf, json_output: bool) -> Result<(), String> {
    let report = pockets_core::validate::validate_path(&path);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| format!("Could not serialize validation report: {err}"))?
        );
        if report.ok {
            return Ok(());
        }
        std::process::exit(1);
    }

    if let Some(manifest) = &report.manifest {
        println!(
            "Pocket: {} (id: {}, v{})",
            manifest.name, manifest.id, manifest.version
        );
    }
    println!("Path:   {}", report.path);
    if report.file_count > 0 {
        println!(
            "Files:  {} ({} bytes)",
            report.file_count, report.total_bytes
        );
    }
    for warning in &report.warnings {
        println!("warning: {warning}");
    }
    if report.ok {
        println!("OK: Pocket manifest, snapshot hygiene, and Containerfile passed validation.");
        Ok(())
    } else {
        for err in &report.errors {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }
}

/// Resolves an optional Pocket selector to its 32-char native project ID.
/// Accepts a native 32-char ID, a unique manifest `metadata.id`, or `None`
/// (resolving the current working directory against linked Pocket folders).
fn resolve_project_id_in(
    store: &pockets_core::projects::Store,
    selector: Option<&str>,
    cwd: &std::path::Path,
) -> Result<String, String> {
    if let Some(raw) = selector {
        if pockets_core::projects::validate_project_id(raw).is_ok() {
            return Ok(raw.to_owned());
        }
        let matches: Vec<_> = store
            .list()?
            .into_iter()
            .filter(|project| project.manifest.metadata.id == raw)
            .collect();
        return match matches.as_slice() {
            [only] => Ok(only.id.clone()),
            [] => Err(format!(
                "No registered Pocket matches '{raw}'. Run `pockets list` to see registered Pockets."
            )),
            many => {
                let ids: Vec<&str> = many.iter().map(|p| p.id.as_str()).collect();
                Err(format!(
                    "Multiple Pockets use manifest id '{raw}' ({}). Pass the full 32-character project ID.",
                    ids.join(", ")
                ))
            }
        };
    }

    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut best_match: Option<(usize, String)> = None;
    for project in store.list()? {
        let Ok(Some(folder)) = pockets_core::development::linked_folder(store, &project.id) else {
            continue;
        };
        let canonical_folder = std::fs::canonicalize(&folder).unwrap_or(folder);
        if canonical_cwd.starts_with(&canonical_folder) {
            let depth = canonical_folder.components().count();
            if best_match
                .as_ref()
                .is_none_or(|(best_depth, _)| depth > *best_depth)
            {
                best_match = Some((depth, project.id));
            }
        }
    }
    best_match.map(|(_, id)| id).ok_or_else(|| {
        "Current folder is not linked to a Pocket. Pass a Pocket ID, run `pockets link .`, or run `pockets list`."
            .to_owned()
    })
}

fn resolve_project_id(ctx: &AppContext, selector: Option<String>) -> Result<String, String> {
    let cwd = std::env::current_dir()
        .map_err(|err| format!("Could not read current directory: {err}"))?;
    resolve_project_id_in(&ctx.store(), selector.as_deref(), &cwd)
}

async fn run_new(
    ctx: AppContext,
    name: String,
    parent: Option<PathBuf>,
    folder: Option<String>,
) -> Result<(), String> {
    let parent_dir = match parent {
        Some(p) => p,
        None => std::env::current_dir()
            .map_err(|err| format!("Could not read current directory: {err}"))?,
    };
    let folder_slug = folder.unwrap_or_else(|| slugify(&name));
    let project = development_commands::create_development_project(
        &ctx,
        parent_dir.clone(),
        name,
        folder_slug.clone(),
        None,
    )
    .await?;
    let dest = parent_dir.join(&folder_slug);
    println!(
        "Created Pocket '{}' (id: {}) at {}",
        project.manifest.metadata.name,
        project.id,
        dest.display()
    );
    println!("Next steps:");
    println!(
        "  1. Open {} in your coding tool (read AGENTS.md and POCKETS.md).",
        dest.display()
    );
    println!("  2. Run `pockets validate` and `npm test` as you iterate, and start Preview in the dashboard.");
    println!("  3. Click Build & start in Pockets when ready to install.");
    Ok(())
}

async fn run_link(ctx: AppContext, path: PathBuf, id: Option<String>) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("Could not inspect '{}': {err}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "'{}' is a symbolic link. Pass the real folder path instead.",
            path.display()
        ));
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|err| format!("Could not resolve '{}': {err}", path.display()))?;
    let project =
        development_commands::link_development_folder(&ctx, id, canonical.clone()).await?;
    println!(
        "Linked Pocket '{}' (id: {}) -> {}",
        project.manifest.metadata.name,
        project.id,
        canonical.display()
    );
    Ok(())
}

async fn run_init(
    ctx: AppContext,
    path: PathBuf,
    name: Option<String>,
    id: Option<String>,
) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("Could not inspect '{}': {err}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "'{}' is a symbolic link. Pass the real folder path instead.",
            path.display()
        ));
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|err| format!("Could not resolve '{}': {err}", path.display()))?;
    let inspection =
        development_commands::inspect_pocketize_folder(&ctx, canonical.clone()).await?;
    if inspection.already_pocket {
        return Err(format!(
            "'{}' already has a pocket.yaml. Run `pockets link \"{}\"` instead.",
            inspection.folder_path, inspection.folder_path
        ));
    }
    if !inspection.blockers.is_empty() {
        return Err(inspection.blockers.join("\n"));
    }
    if let Some(in_place_blocker) = inspection.in_place_blocker {
        return Err(in_place_blocker);
    }
    let resolved_name = name
        .clone()
        .unwrap_or_else(|| inspection.suggested_name.clone());
    let resolved_id = id.unwrap_or_else(|| {
        if let Some(explicit_name) = &name {
            pockets_core::pocketize::slugify_folder_name(explicit_name)
        } else {
            inspection.suggested_id.clone()
        }
    });
    let outcome = development_commands::pocketize_development_folder(
        &ctx,
        canonical.clone(),
        resolved_name,
        resolved_id,
    )
    .await?;
    println!(
        "Pocketized '{}' (id: {}) at {}",
        outcome.project.manifest.metadata.name,
        outcome.project.id,
        canonical.display()
    );
    if !outcome.files_added.is_empty() {
        println!("Added: {}", outcome.files_added.join(", "));
    }
    if !outcome.files_updated.is_empty() {
        println!("Updated: {}", outcome.files_updated.join(", "));
    }
    println!("\nNext step — paste this prompt into your coding tool:");
    println!("  {}", outcome.ai_prompt);
    Ok(())
}

async fn run_add(ctx: AppContext, source: String, branch: Option<String>) -> Result<(), String> {
    let project = github_install::add_github_pocket(&ctx, &source, branch.as_deref(), None).await?;
    println!(
        "Added Pocket '{}' (id: {}). Open Pockets to review, configure variables, and click Build & start.",
        project.manifest.metadata.name, project.id
    );
    Ok(())
}

async fn run_start(ctx: AppContext, id: Option<String>) -> Result<(), String> {
    let resolved = resolve_project_id(&ctx, id)?;
    if let Some(warning) = project_lifecycle::check_project_memory_budget(&ctx, &resolved).await {
        eprintln!("warning: {warning}");
    }
    let view = project_lifecycle::start_project(&ctx, resolved).await?;
    println!(
        "{:?} (ready={}) {}",
        view.status.state,
        view.ready,
        view.status.url.as_deref().unwrap_or("")
    );
    Ok(())
}

async fn run_stop(ctx: AppContext, id: Option<String>) -> Result<(), String> {
    let resolved = resolve_project_id(&ctx, id)?;
    let view = project_lifecycle::stop_project(&ctx, resolved).await?;
    println!("{:?}: {}", view.status.state, view.status.message);
    Ok(())
}

async fn run_status(ctx: AppContext, id: Option<String>, json_output: bool) -> Result<(), String> {
    let resolved = resolve_project_id(&ctx, id)?;
    let store = ctx.store();
    let project = store.load(&resolved)?;
    let linked_folder_path = pockets_core::development::linked_folder(&store, &resolved)
        .ok()
        .flatten();
    let linked_folder = linked_folder_path.as_ref().map(|p| p.display().to_string());
    let validation = linked_folder_path
        .as_deref()
        .map(pockets_core::validate::validate_path)
        .or_else(|| {
            store
                .source_path(&resolved)
                .ok()
                .map(|p| pockets_core::validate::validate_path(&p))
        });
    let ready_to_build = validation.as_ref().is_none_or(|r| r.ready_to_build);
    let build_blockers = validation.map(|r| r.errors).unwrap_or_default();
    let view = project_lifecycle::project_status(&ctx, resolved.clone()).await?;
    if json_output {
        let payload = serde_json::json!({
            "id": project.id,
            "manifestId": project.manifest.metadata.id,
            "name": project.manifest.metadata.name,
            "version": project.manifest.metadata.version,
            "phase": project.phase,
            "readyToBuild": ready_to_build,
            "buildBlockers": build_blockers,
            "networkMode": project.network_mode,
            "desiredRunning": project.desired_running,
            "hasPendingChanges": project.has_pending_changes(),
            "linkedFolder": linked_folder,
            "status": view,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|err| format!("Could not serialize Pocket status: {err}"))?
        );
        return Ok(());
    }
    println!(
        "{:?} (ready={}) {}",
        view.status.state,
        view.ready,
        view.status.url.as_deref().unwrap_or("")
    );
    Ok(())
}

async fn run_logs(
    ctx: AppContext,
    id: Option<String>,
    preview: bool,
    tail: Option<u32>,
    json_output: bool,
) -> Result<(), String> {
    let resolved = resolve_project_id(&ctx, id)?;
    let output = if preview {
        pockets_core::project_preview::project_preview_logs_direct(&ctx, resolved.clone(), tail)
            .await?
    } else {
        project_lifecycle::project_logs(&ctx, resolved.clone(), tail).await?
    };
    if json_output {
        let payload = serde_json::json!({
            "id": resolved,
            "environment": if preview { "preview" } else { "installed" },
            "logs": output,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|err| format!("Could not serialize logs: {err}"))?
        );
        return Ok(());
    }
    if !output.is_empty() {
        print!("{output}");
        if !output.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_end_matches('-');
    if trimmed.is_empty() {
        "my-pocket".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

async fn run_service(
    ctx: AppContext,
    action: ServiceAction,
    flags: ServerFlags,
    explicit_data_dir: Option<PathBuf>,
) -> Result<(), String> {
    if flags.port == 0 && !matches!(action, ServiceAction::Uninstall) {
        return Err("Port must be between 1 and 65535 for `pockets service`.".to_owned());
    }
    let validated_public_url = match flags.public_url.as_deref() {
        Some(raw) => Some(server::parse_trusted_origin(raw)?.origin),
        None => None,
    };
    let headless = is_headless_session();
    let enable_tailscale = should_enable_tailscale_dashboard(&flags, headless);
    let config = service::ServiceConfig {
        port: flags.port,
        enable_tailscale,
        public_url: validated_public_url.clone(),
        data_dir: explicit_data_dir,
    };
    match action {
        ServiceAction::Print => {
            print!("{}", service::render_template(&config));
            Ok(())
        }
        ServiceAction::Install => {
            let outcome = service::install(&config).await?;
            let token = server::load_or_create_session_token(&ctx)?;
            println!(
                "Installed and started background service at {}",
                outcome.path.display()
            );
            if outcome.linger_enabled == Some(false) {
                let user = std::env::var("USER").unwrap_or_else(|_| "$USER".to_owned());
                println!(
                    "Note: Run once so Pockets stays running after SSH disconnect: sudo loginctl enable-linger {user}"
                );
            }
            // Wait briefly for the freshly started daemon to become reachable (and publish its remote URL if enabled).
            let mut remote_url = flags.public_url.clone();
            let mut running_port = None;
            for _ in 0..10 {
                if let Some(rec) = server::read_daemon_record(&ctx) {
                    if server::probe_running_daemon(&rec).await {
                        running_port = Some(rec.port);
                        if remote_url.is_none() && rec.remote_url.is_some() {
                            remote_url = rec.remote_url;
                        }
                        if !enable_tailscale || remote_url.is_some() {
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if enable_tailscale && remote_url.is_none() {
                remote_url = tailscale::active_port_serve_url(flags.port).await;
            }
            let effective_port = running_port.unwrap_or(flags.port);
            let local_boot = if let Some(port) = running_port {
                server::request_bootstrap_code(port, &token)
                    .await
                    .ok()
                    .map(|code| server::bootstrap_code_url(port, &code))
            } else {
                None
            };
            let remote_boot = match (running_port, remote_url.as_deref()) {
                (Some(port), Some(remote)) => {
                    let boot = server::request_bootstrap_code(port, &token)
                        .await
                        .ok()
                        .map(|code| server::bootstrap_code_url_for(remote, &code));
                    Some((remote, boot))
                }
                (None, Some(remote)) => Some((remote, None)),
                (_, None) => None,
            };
            print_and_maybe_open_dashboard(
                effective_port,
                local_boot.as_deref(),
                remote_boot
                    .as_ref()
                    .map(|(base, boot)| (*base, boot.as_deref())),
                headless,
                false,
            )
            .await;
            Ok(())
        }
        ServiceAction::Uninstall => {
            let _ = tailscale::disable_port_serve(flags.port).await;
            let path = service::uninstall().await?;
            println!(
                "Stopped and removed background service at {}",
                path.display()
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn parses_tailscale_and_public_url_flags() {
        let cli = parse_cli(&[
            "serve".to_owned(),
            "--port".to_owned(),
            "19000".to_owned(),
            "--tailscale".to_owned(),
            "--public-url".to_owned(),
            "https://pockets.example.com".to_owned(),
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Serve(flags)) => {
                assert_eq!(flags.port, 19000);
                assert_eq!(flags.tailscale, Some(true));
                assert_eq!(
                    flags.public_url.as_deref(),
                    Some("https://pockets.example.com")
                );
            }
            _ => panic!("expected Serve command"),
        }

        let ts_on = parse_cli(&["tailscale".to_owned(), "on".to_owned()]).unwrap();
        assert!(matches!(
            ts_on.command,
            Some(Commands::Tailscale {
                action: TailscaleAction::On,
                port: server::DEFAULT_PORT
            })
        ));
    }

    #[test]
    fn parses_url_and_auth_rotate_commands() {
        let url_default = parse_cli(&["url".to_owned()]).unwrap();
        assert!(matches!(
            url_default.command,
            Some(Commands::Url {
                rotate: false,
                origin: None
            })
        ));

        let url_rotate = parse_cli(&[
            "url".to_owned(),
            "--rotate".to_owned(),
            "--origin".to_owned(),
            "http://localhost:1420".to_owned(),
        ])
        .unwrap();
        match url_rotate.command {
            Some(Commands::Url { rotate, origin }) => {
                assert!(rotate);
                assert_eq!(origin.as_deref(), Some("http://localhost:1420"));
            }
            _ => panic!("expected Url command"),
        }

        let auth_rotate = parse_cli(&["auth".to_owned(), "rotate".to_owned()]).unwrap();
        assert!(matches!(
            auth_rotate.command,
            Some(Commands::Auth {
                action: AuthAction::Rotate
            })
        ));

        assert!(parse_cli(&["auth".to_owned()]).is_err());
        assert!(parse_cli(&["auth".to_owned(), "unknown".to_owned()]).is_err());
        assert!(parse_cli(&["url".to_owned(), "--unknown".to_owned()]).is_err());
    }

    #[test]
    fn parses_uninstall_command() {
        let plain = parse_cli(&["uninstall".to_owned()]).unwrap();
        assert!(matches!(
            plain.command,
            Some(Commands::Uninstall(uninstall::UninstallFlags {
                yes: false,
                remove_data: None,
                uninstall_podman: None,
            }))
        ));

        let with_flags = parse_cli(&[
            "uninstall".to_owned(),
            "-y".to_owned(),
            "--remove-data".to_owned(),
            "--uninstall-podman".to_owned(),
        ])
        .unwrap();
        assert!(matches!(
            with_flags.command,
            Some(Commands::Uninstall(uninstall::UninstallFlags {
                yes: true,
                remove_data: Some(true),
                uninstall_podman: Some(true),
            }))
        ));
    }

    #[test]
    fn parses_init_command() {
        let default = parse_cli(&["init".to_owned()]).unwrap();
        assert!(matches!(
            default.command,
            Some(Commands::Init {
                path,
                name: None,
                id: None,
            }) if path == Path::new(".")
        ));

        let with_args = parse_cli(&[
            "init".to_owned(),
            "./my-app".to_owned(),
            "--name".to_owned(),
            "My App".to_owned(),
            "--id".to_owned(),
            "my-app".to_owned(),
        ])
        .unwrap();
        match with_args.command {
            Some(Commands::Init { path, name, id }) => {
                assert_eq!(path, PathBuf::from("./my-app"));
                assert_eq!(name.as_deref(), Some("My App"));
                assert_eq!(id.as_deref(), Some("my-app"));
            }
            _ => panic!("expected Init command"),
        }

        assert!(parse_cli(&["init".to_owned(), "--unknown".to_owned()]).is_err());
    }

    #[test]
    fn serve_startup_lines_never_include_credentials() {
        let dev_lines = format_serve_startup_lines(
            18786,
            Some("http://localhost:1420"),
            Some("https://my-vm.tail1234.ts.net:18786"),
        );
        let dev_joined = dev_lines.join("\n");
        assert!(dev_joined.contains("http://127.0.0.1:18786"));
        assert!(dev_joined.contains("Dev dashboard URL: http://localhost:1420/"));
        assert!(dev_joined.contains("Local dashboard URL: http://pockets.localhost:18786/"));
        assert!(dev_joined.contains("Remote dashboard URL: https://my-vm.tail1234.ts.net:18786/"));
        assert!(dev_joined.contains("pockets url --origin http://localhost:1420"));
        assert!(!dev_joined.contains("pockets open"));
        assert!(!dev_joined.contains("?token="));
        assert!(!dev_joined.contains("?code="));
        assert!(!dev_joined.contains("/auth/bootstrap"));

        let prod_lines = format_serve_startup_lines(18786, None, None);
        let prod_joined = prod_lines.join("\n");
        assert!(prod_joined.contains("Run `pockets` to open in your default browser"));
        assert!(
            prod_joined.contains("`pockets url` for a one-time sign-in link for another browser")
        );
        assert!(!prod_joined.contains("?token="));
        assert!(!prod_joined.contains("?code="));
        assert!(!prod_joined.contains("/auth/bootstrap"));
    }

    #[test]
    fn background_service_tip_matches_install_method() {
        use pockets_core::app_update::InstallMethod;
        use std::path::PathBuf;

        let brew = InstallMethod::Homebrew {
            prefix: PathBuf::from("/opt/homebrew"),
            has_brew_podman: true,
        };
        assert_eq!(
            background_service_tip(&brew),
            Some("Tip: run 'brew services start pockets' to keep the dashboard running in the background.")
        );

        let binary = InstallMethod::Binary {
            exe_path: PathBuf::from("/usr/local/bin/pockets"),
        };
        assert_eq!(
            background_service_tip(&binary),
            Some("Tip: run 'pockets service install' to keep the dashboard running in the background.")
        );

        assert_eq!(background_service_tip(&InstallMethod::Development), None);
    }

    #[test]
    fn parses_logs_command() {
        let cwd_default = parse_cli(&["logs".to_owned()]).unwrap();
        assert!(matches!(
            cwd_default.command,
            Some(Commands::Logs {
                id: None,
                preview: false,
                tail: None,
                json: false,
            })
        ));

        let installed = parse_cli(&["logs".to_owned(), "abc123".to_owned()]).unwrap();
        assert!(matches!(
            installed.command,
            Some(Commands::Logs {
                id: Some(id),
                preview: false,
                tail: None,
                json: false,
            }) if id == "abc123"
        ));

        let with_opts = parse_cli(&[
            "logs".to_owned(),
            "abc123".to_owned(),
            "--preview".to_owned(),
            "--tail".to_owned(),
            "50".to_owned(),
            "--json".to_owned(),
        ])
        .unwrap();
        assert!(matches!(
            with_opts.command,
            Some(Commands::Logs {
                id: Some(id),
                preview: true,
                tail: Some(50),
                json: true,
            }) if id == "abc123"
        ));

        assert!(parse_cli(&[
            "logs".to_owned(),
            "abc".to_owned(),
            "--tail".to_owned(),
            "bad".to_owned()
        ])
        .is_err());
    }

    #[test]
    fn parses_validate_and_json_agent_commands() {
        let default_validate = parse_cli(&["validate".to_owned()]).unwrap();
        assert!(matches!(
            default_validate.command,
            Some(Commands::Validate { path, json: false }) if path == Path::new(".")
        ));

        let json_validate = parse_cli(&[
            "validate".to_owned(),
            "./app".to_owned(),
            "--json".to_owned(),
        ])
        .unwrap();
        assert!(matches!(
            json_validate.command,
            Some(Commands::Validate { path, json: true }) if path == Path::new("./app")
        ));

        let list_json = parse_cli(&["list".to_owned(), "--json".to_owned()]).unwrap();
        assert!(matches!(
            list_json.command,
            Some(Commands::List { json: true })
        ));

        let doctor_json = parse_cli(&["doctor".to_owned(), "--json".to_owned()]).unwrap();
        assert!(matches!(
            doctor_json.command,
            Some(Commands::Doctor {
                bootstrap: false,
                json: true
            })
        ));

        let status_cwd = parse_cli(&["status".to_owned(), "--json".to_owned()]).unwrap();
        assert!(matches!(
            status_cwd.command,
            Some(Commands::Status {
                id: None,
                json: true
            })
        ));
    }

    #[test]
    fn resolves_project_by_linked_folder_and_manifest_id() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = pockets_core::projects::Store::new(dir.path().join("projects"));
        let pocket_dir = dir.path().join("my-app");
        let sub_dir = pocket_dir.join("public");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            pocket_dir.join("pocket.yaml"),
            include_str!("../../../examples/hello-pocket/pocket.yaml"),
        )
        .unwrap();
        std::fs::write(
            pocket_dir.join("Containerfile"),
            "FROM docker.io/library/node:24-alpine\nUSER node\n",
        )
        .unwrap();

        let project = pockets_core::development::link(&store, None, &pocket_dir).unwrap();
        assert_eq!(
            resolve_project_id_in(&store, None, &pocket_dir).unwrap(),
            project.id
        );
        assert_eq!(
            resolve_project_id_in(&store, None, &sub_dir).unwrap(),
            project.id
        );
        assert_eq!(
            resolve_project_id_in(&store, Some("hello-pocket"), dir.path()).unwrap(),
            project.id
        );
        assert_eq!(
            resolve_project_id_in(&store, Some(&project.id), dir.path()).unwrap(),
            project.id
        );
        assert!(resolve_project_id_in(&store, None, dir.path()).is_err());
    }
}

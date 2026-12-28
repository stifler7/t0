use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use t0_core::{T0Config, expand_tilde, tailscale_ip};
use t0_terminal::{PaneKind, detect_backend};

#[derive(Parser)]
#[command(
    name = "t0",
    version,
    about = "Terminal Zero (t0) — zero-harness Rust control plane for terminal AI agents"
)]
struct Cli {
    /// Override path to config.toml (default: ~/.config/t0/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Auto-discover host terminal, local profiles (.codex*, .claude*, agy), and write config.toml
    Init {
        /// Overwrite an existing config.toml
        #[arg(long)]
        force: bool,
    },
    /// Launch the Ratatui sidebar inside your terminal
    Ui {
        /// Initial working directory
        #[arg(long, short = 'd')]
        workdir: Option<PathBuf>,
    },
    /// List panes discovered via the active terminal adapter
    Panes {
        #[arg(long)]
        json: bool,
    },
    /// Compact status output (useful for WezTerm / Kitty tab bars)
    Status {
        #[arg(long)]
        bar: bool,
    },
    /// Print resolved config path and active terminal adapter
    Info,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Ui { workdir: None }) {
        Commands::Init { force } => cmd_init(cli.config.as_deref(), force),
        Commands::Ui { workdir } => cmd_ui(cli.config.as_deref(), workdir),
        Commands::Panes { json } => cmd_panes(cli.config.as_deref(), json),
        Commands::Status { bar } => cmd_status(cli.config.as_deref(), bar),
        Commands::Info => cmd_info(cli.config.as_deref()),
    }
}

fn cmd_init(config_override: Option<&std::path::Path>, force: bool) -> Result<()> {
    let path = config_override
        .map(PathBuf::from)
        .unwrap_or_else(T0Config::default_path);
    if path.exists() && !force {
        println!("Config already exists at {}", path.display());
        println!("Run `t0 init --force` to regenerate.");
        return Ok(());
    }
    let cfg = T0Config::discover();
    cfg.save(&path)?;
    let backend = detect_backend(&cfg.general.terminal);
    println!("Initialized Terminal Zero (t0) config:");
    println!("  config   : {}", path.display());
    println!("  terminal : {} (auto)", backend.name());
    println!(
        "  profiles : {} ({})",
        cfg.profiles.len(),
        cfg.profiles
            .iter()
            .map(|p| format!("[{}] {}", p.key, p.name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  shells   : {}",
        cfg.shells
            .iter()
            .map(|s| format!("[{}] {}", s.key, s.name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(ip) = tailscale_ip() {
        println!("  tailscale: {ip}:{}", cfg.server.port);
    } else {
        println!("  tailscale: not detected (localhost only)");
    }
    Ok(())
}

fn cmd_ui(config_override: Option<&std::path::Path>, workdir: Option<PathBuf>) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let dir = workdir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| expand_tilde("~"));
    let _final_dir = t0_tui::run_sidebar(cfg, backend, &dir)?;
    Ok(())
}

fn cmd_panes(config_override: Option<&std::path::Path>, json: bool) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let panes = backend.list_panes()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&panes)?);
        return Ok(());
    }
    if panes.is_empty() {
        println!("No panes reported by adapter '{}'.", backend.name());
        return Ok(());
    }
    for p in panes {
        let tag = match p.kind {
            PaneKind::Agent(ref a) => format!("agent:{a}"),
            PaneKind::Tool(ref t) => format!("tool:{t}"),
            PaneKind::IdleShell => "idle".into(),
            PaneKind::BusyShell => "shell".into(),
            PaneKind::Sidebar => "sidebar".into(),
        };
        println!(
            "#{:<4} tab:{:<3} {:<14} {}",
            p.pane_id, p.tab_id, tag, p.title
        );
    }
    Ok(())
}

fn cmd_status(config_override: Option<&std::path::Path>, bar: bool) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let panes = backend.list_panes().unwrap_or_default();
    let agents = panes
        .iter()
        .filter(|p| matches!(p.kind, PaneKind::Agent(_)))
        .count();
    let idle = panes
        .iter()
        .filter(|p| p.kind == PaneKind::IdleShell)
        .count();
    let ts = tailscale_ip().unwrap_or_else(|| "local".into());
    if bar {
        println!("t0 · agents:{agents} idle:{idle} · {ts}");
    } else {
        println!(
            "t0 | adapter={} | panes={} | agents={} | idle={} | tailscale={}",
            backend.name(),
            panes.len(),
            agents,
            idle,
            ts
        );
    }
    Ok(())
}

fn cmd_info(config_override: Option<&std::path::Path>) -> Result<()> {
    let (cfg, path) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let caps = backend.capabilities();
    println!("Terminal Zero (t0) v{}", env!("CARGO_PKG_VERSION"));
    println!("  config   : {} (exists={})", path.display(), path.exists());
    println!("  adapter  : {}", backend.name());
    println!(
        "  caps     : list={} spawn={} read={} send={} focus={} kill={}",
        caps.can_list, caps.can_spawn, caps.can_read, caps.can_send, caps.can_focus, caps.can_kill
    );
    println!("  profiles : {}", cfg.profiles.len());
    println!("  tailscale: {}", tailscale_ip().unwrap_or_else(|| "none".into()));
    Ok(())
}

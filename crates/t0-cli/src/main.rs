mod browser;
mod daemon;
mod host;
mod mcp_stdio;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use t0_agents::{
    GuardrailLevel, compute_usage_analytics, fetch_live_quotas, handle_hook_stdin, install_hooks,
    read_recent_transcript, recommend_next_profile_guarded, scan_all_profiles, uninstall_hooks,
};
use t0_bots::{default_bots_dir, discover_bots, init_sample_bot};
use t0_core::{AccessMode, T0Config, expand_tilde, tailscale_ip};
use t0_orch::{OrchEngine, SpawnWorkerRequest};
use t0_server::{DaemonBridge, load_or_create_token, pairing_url, render_pairing_qr};
use t0_store::{PaneStateRecord, Store};
use t0_terminal::{PaneInfo, PaneKind, SplitDirection, detect_backend};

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

    /// Query a federated remote t0 daemon configured in [hosts.<name>]
    #[arg(long, global = true)]
    host: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Auto-discover host terminal, local profiles (.codex*, .claude*, agy), and write config.toml
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Launch the Ratatui cockpit (or compact sidebar) inside your terminal
    Ui {
        #[arg(long, short = 'd')]
        workdir: Option<PathBuf>,
        #[arg(long)]
        sidebar: bool,
    },
    /// Run the local + Tailscale HTTP/WebSocket daemon & embedded Mobile PWA
    Daemon {
        /// Bind target: `tailscale`, `127.0.0.1`, or an explicit Tailscale IP
        #[arg(long)]
        bind: Option<String>,
        /// Port (default from config.toml: 7420)
        #[arg(long)]
        port: Option<u16>,
        /// Print Mobile PWA pairing QR code on startup when bound to Tailscale
        #[arg(long)]
        qr: bool,
    },
    /// Print Mobile PWA Tailscale URL and terminal QR code
    Pair {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Report-only hook handler invoked by Claude / Codex / Agy native hooks (<25ms, zero stdout)
    Hook {
        /// Provider name: claude | codex | agy
        provider: String,
    },
    /// Manage opt-in report-only hooks in native agent configs (with .t0.bak backups)
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
    /// Multi-profile incremental JSONL token usage and live provider quotas
    Usage {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        quotas: bool,
        #[arg(long)]
        reset: bool,
    },
    /// Read-only transcript lens for a profile's most recent session JSONL
    Chat {
        /// Profile name from config.toml (e.g. codex-plus, claude-work, agy)
        profile: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// SQLite WAL multi-agent DAG orchestrator
    Orch {
        #[command(subcommand)]
        action: OrchAction,
    },
    /// Persistent SOUL.md / MEMORY.md heartbeat bots
    Bot {
        #[command(subcommand)]
        action: BotAction,
    },
    /// List panes discovered via the active terminal adapter
    Panes {
        #[arg(long)]
        json: bool,
    },
    /// Compact status output (for WezTerm / Kitty tab bars)
    Status {
        #[arg(long)]
        bar: bool,
    },
    /// Print resolved config, adapter capabilities, and Tailscale status
    Info,
    /// Run an MCP JSON-RPC 2.0 server over stdio
    Mcp {
        /// Capability ceiling: read_only | supervised | full_access
        #[arg(long, default_value = "supervised")]
        access: String,
    },
    /// Manage federated remote t0 hosts
    Host {
        #[command(subcommand)]
        action: HostAction,
    },
    /// Inspect web pages with a local headless browser
    Browser {
        #[command(subcommand)]
        action: BrowserAction,
    },
}

#[derive(Subcommand)]
enum HostAction {
    List {
        #[arg(long)]
        json: bool,
    },
    Add {
        name: String,
        #[arg(long)]
        url: String,
        #[arg(long, default_value = "T0_HOST_TOKEN")]
        token_env: String,
        #[arg(long)]
        ssh: Option<String>,
    },
    Ping {
        name: String,
    },
}

#[derive(Subcommand)]
enum BrowserAction {
    Inspect {
        url: String,
        #[arg(long)]
        screenshot: Option<PathBuf>,
        #[arg(long)]
        pane: Option<String>,
    },
}

#[derive(Subcommand)]
enum HooksAction {
    Install,
    Uninstall,
}

#[derive(Subcommand)]
enum OrchAction {
    RunCreate {
        #[arg(long)]
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        objective: String,
    },
    Runs {
        #[arg(long)]
        json: bool,
    },
    TaskCreate {
        #[arg(long)]
        id: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        spec: String,
        /// Comma-separated task dependency IDs
        #[arg(long, default_value = "")]
        deps: String,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        verify_cmd: Option<String>,
        #[arg(long)]
        spec_file: Option<String>,
    },
    Tasks {
        #[arg(long)]
        run: String,
        #[arg(long)]
        json: bool,
    },
    Spawn {
        #[arg(long)]
        task: String,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        worktree: bool,
        #[arg(long, default_value_t = 1800)]
        lease_secs: i64,
        #[arg(long)]
        access: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        parent_dispatch: Option<String>,
        #[arg(long)]
        ignore_quota: bool,
    },
    Ask {
        #[arg(long)]
        run: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        question: String,
        #[arg(long)]
        options: Option<String>,
    },
    Reply {
        #[arg(long)]
        run: String,
        #[arg(long)]
        id: i64,
        #[arg(long)]
        body: String,
        #[arg(long)]
        wake: bool,
    },
    Deny {
        #[arg(long)]
        pane: String,
        #[arg(long)]
        reason: Option<String>,
    },
    WorkerRead {
        #[arg(long)]
        dispatch: String,
        #[arg(long)]
        lines: Option<i32>,
    },
    WorkerStop {
        #[arg(long)]
        dispatch: String,
    },
    WorkerRelease {
        #[arg(long)]
        dispatch: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    LeaseRenew {
        #[arg(long)]
        task: String,
        #[arg(long)]
        dispatch: String,
        #[arg(long, default_value_t = 1800)]
        lease_secs: i64,
    },
    Fanout {
        #[arg(long)]
        run: String,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        worktree: bool,
        #[arg(long, default_value_t = 4)]
        max_workers: usize,
        #[arg(long)]
        access: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long, default_value_t = 1800)]
        lease_secs: i64,
        #[arg(long)]
        ignore_quota: bool,
    },
    ReviewLoop {
        #[arg(long)]
        run: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        spec: String,
        #[arg(long)]
        spec_file: Option<String>,
        #[arg(long)]
        verify_cmd: Option<String>,
        #[arg(long, default_value_t = 1)]
        rounds: u32,
    },
    Diff {
        #[arg(long)]
        dispatch: String,
        #[arg(long, default_value_t = 65536)]
        max_bytes: usize,
    },
    Comment {
        #[arg(long)]
        dispatch: String,
        #[arg(long)]
        file: String,
        #[arg(long)]
        line: Option<i64>,
        #[arg(long, default_value = "note")]
        severity: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        send: bool,
    },
    Verify {
        #[arg(long)]
        task: String,
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    Done {
        #[arg(long)]
        task: String,
        #[arg(long)]
        dispatch: String,
        #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
        ok: bool,
        #[arg(long)]
        summary: String,
    },
    GateCreate {
        #[arg(long)]
        id: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        question: String,
        #[arg(long)]
        options: String,
    },
    GateResolve {
        #[arg(long)]
        id: String,
        #[arg(long)]
        resolution: String,
    },
    /// List A2A ask/reply/done/failed messages for an orchestration run
    Messages {
        #[arg(long)]
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// List worker dispatches for an orchestration run
    Dispatches {
        #[arg(long)]
        run: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum WorktreeAction {
    List {
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Sweep {
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        run: String,
    },
}

#[derive(Subcommand)]
enum BotAction {
    List {
        #[arg(long)]
        json: bool,
    },
    Init {
        name: String,
        #[arg(long, default_value = "codex")]
        profile: String,
    },
    Run {
        name: String,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        ignore_quota: bool,
    },
    Runs {
        #[arg(long)]
        bot: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

fn open_store(cfg: &T0Config) -> Result<Store> {
    let db_path = expand_tilde(&cfg.general.db_path);
    Store::open(&db_path)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg_override = cli.config.as_deref();
    let host_name = cli.host.as_deref();
    match cli.command.unwrap_or(Commands::Ui {
        workdir: None,
        sidebar: false,
    }) {
        Commands::Init { force } => cmd_init(cfg_override, force),
        Commands::Ui { workdir, sidebar } => cmd_ui(cfg_override, workdir, sidebar),
        Commands::Daemon { bind, port, qr } => cmd_daemon(cfg_override, bind, port, qr),
        Commands::Pair { port } => cmd_pair(cfg_override, port),
        Commands::Hook { provider } => cmd_hook(cfg_override, &provider),
        Commands::Hooks { action } => cmd_hooks(cfg_override, action),
        Commands::Usage {
            json,
            quotas,
            reset,
        } => cmd_usage(cfg_override, host_name, json, quotas, reset),
        Commands::Chat {
            profile,
            limit,
            json,
        } => cmd_chat(cfg_override, &profile, limit, json),
        Commands::Orch { action } => cmd_orch(cfg_override, host_name, action),
        Commands::Bot { action } => cmd_bot(cfg_override, action),
        Commands::Panes { json } => cmd_panes(cfg_override, host_name, json),
        Commands::Status { bar } => cmd_status(cfg_override, bar),
        Commands::Info => cmd_info(cfg_override),
        Commands::Mcp { access } => cmd_mcp(cfg_override, &access),
        Commands::Host { action } => cmd_host(cfg_override, action),
        Commands::Browser { action } => cmd_browser(cfg_override, action),
    }
}

fn cmd_init(config_override: Option<&Path>, force: bool) -> Result<()> {
    let path = config_override
        .map(PathBuf::from)
        .unwrap_or_else(T0Config::default_path);
    if path.exists() && !force {
        println!("Config already exists at {}", path.display());
        println!("Run `t0 init --force` to regenerate.");
        return Ok(());
    }
    let mut cfg = T0Config::discover();
    if tailscale_ip().is_none() {
        cfg.server.bind = "127.0.0.1".to_string();
    }
    cfg.save(&path)?;
    let _ = open_store(&cfg)?;
    let backend = detect_backend(&cfg.general.terminal);
    println!("Initialized Terminal Zero (t0):");
    println!("  config   : {}", path.display());
    println!(
        "  database : {}",
        expand_tilde(&cfg.general.db_path).display()
    );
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
        "  tailscale: {}",
        tailscale_ip()
            .map(|ip| format!("{ip}:{}", cfg.server.port))
            .unwrap_or_else(|| "not detected (localhost only)".into())
    );
    println!("\nNext steps:");
    println!("  1. t0 ui           (press ? for interactive guide)");
    println!("  2. t0 usage --quotas");
    println!("  3. t0 orch --help  (1 orchestrator + sub-agents + A2A)");
    println!("  4. t0 daemon --qr  (Tailscale mobile)");
    Ok(())
}

fn cmd_ui(config_override: Option<&Path>, workdir: Option<PathBuf>, sidebar: bool) -> Result<()> {
    let raw_config_path = config_override
        .map(PathBuf::from)
        .unwrap_or_else(T0Config::default_path);
    let config_path = std::path::absolute(&raw_config_path).unwrap_or(raw_config_path);
    let (mut cfg, loaded_path) = T0Config::load_or_discover(Some(&config_path))?;
    let path = std::path::absolute(&loaded_path).unwrap_or(loaded_path);
    if !path.exists() {
        if tailscale_ip().is_none() {
            cfg.server.bind = "127.0.0.1".to_string();
        }
        if let Err(err) = cfg.save(&path) {
            eprintln!("t0 ui: failed to save config {}: {err:#}", path.display());
            return Err(err);
        }
    }
    if let Err(err) = open_store(&cfg) {
        eprintln!("t0 ui: warning: failed to open store: {err:#}");
    }
    let backend = detect_backend(&cfg.general.terminal);
    let dir = workdir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| expand_tilde("~"));
    let cfg_for_pair = cfg.clone();
    let pairing_provider: t0_tui::PairingProvider = Arc::new(move || {
        let (qr, addr) = build_pairing_display(&cfg_for_pair, None)?;
        Ok((qr, format!("http://{addr}/")))
    });
    let _final_dir = t0_tui::run_cockpit_with_services(
        cfg,
        Some(&path),
        backend,
        &dir,
        sidebar,
        Some(pairing_provider),
    )?;
    Ok(())
}

fn cmd_daemon(
    config_override: Option<&Path>,
    bind: Option<String>,
    port: Option<u16>,
    qr: bool,
) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let store = Arc::new(open_store(&cfg)?);
    let backend: Arc<dyn t0_terminal::TerminalBackend> =
        Arc::from(detect_backend(&cfg.general.terminal));
    daemon::run_daemon(cfg, backend, store, bind.as_deref(), port, qr)
}

pub fn build_pairing_display(
    cfg: &T0Config,
    port_override: Option<u16>,
) -> Result<(String, std::net::SocketAddr)> {
    let port = port_override.unwrap_or(cfg.server.port);
    let addr = t0_server::resolve_bind_addr(&cfg.server.bind, port)?;
    if addr.ip().is_loopback() {
        anyhow::bail!(
            "server.bind resolves to loopback ({addr}); connect Tailscale and set server.bind = \"tailscale\" to pair a phone"
        );
    }
    let token = load_or_create_token(&daemon::token_path())?;
    let url = pairing_url(addr, &token);
    let qr = render_pairing_qr(&url)?;
    Ok((qr, addr))
}

fn cmd_pair(config_override: Option<&Path>, port_override: Option<u16>) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let (qr, addr) = build_pairing_display(&cfg, port_override)?;
    println!("Scan on your phone (Tailscale connected):\n");
    println!("{qr}");
    println!("URL  : http://{addr}/  (token embedded in QR)");
    println!("Tip  : keep `t0 daemon` running in another terminal.");
    Ok(())
}

fn cmd_hook(config_override: Option<&Path>, provider: &str) -> Result<()> {
    let port = T0Config::load_or_discover(config_override)
        .map(|(c, _)| c.server.port)
        .unwrap_or(7420);
    let endpoint = format!("http://127.0.0.1:{port}/internal/hook");
    // Hard invariant: never write stdout, never fail the calling CLI.
    let _ = handle_hook_stdin(provider, &endpoint, 256 * 1024);
    Ok(())
}

fn cmd_hooks(config_override: Option<&Path>, action: HooksAction) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    match action {
        HooksAction::Install => {
            let exe = std::env::current_exe().context("resolving current t0 executable path")?;
            let modified = install_hooks(&cfg, &exe)?;
            println!("Installed report-only t0 hooks ({} files):", modified.len());
            for f in modified {
                println!("  {f}");
            }
        }
        HooksAction::Uninstall => {
            let modified = uninstall_hooks(&cfg)?;
            println!("Removed t0-managed hooks ({} files):", modified.len());
            for f in modified {
                println!("  {f}");
            }
        }
    }
    Ok(())
}

fn cmd_usage(
    config_override: Option<&Path>,
    host_name: Option<&str>,
    json_out: bool,
    include_quotas: bool,
    reset: bool,
) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    if let Some(remote) = host_name {
        let val = host::fetch_remote_json(&cfg, remote, "/api/usage")?;
        if json_out {
            println!("{}", serde_json::to_string_pretty(&val)?);
        } else {
            let files = val["summary"]["files_scanned"].as_u64().unwrap_or(0);
            let in_tok = val["summary"]["input_tokens"].as_u64().unwrap_or(0);
            let out_tok = val["summary"]["output_tokens"].as_u64().unwrap_or(0);
            println!("Host '{remote}' usage: files={files} in={in_tok} out={out_tok}");
            if let Some(today_tok) = val["analytics"]["today_tokens"].as_u64() {
                let cache_hit = val["analytics"]["cache_hit_ratio"]
                    .as_f64()
                    .map(|r| format!("{:.1}%", r * 100.0))
                    .unwrap_or_else(|| "n/a".to_string());
                println!("Today's fresh tokens: {today_tok} | 14d Cache Hit: {cache_hit}");
            }
            if let Some(profiles) = val["profiles"].as_array() {
                for q in profiles {
                    println!(
                        "  {:<16} {:<10} {:>5.1}%",
                        q["profile"].as_str().unwrap_or("?"),
                        q["window_name"].as_str().unwrap_or("?"),
                        q["used_percent"].as_f64().unwrap_or(0.0)
                    );
                }
            }
        }
        return Ok(());
    }
    let store = open_store(&cfg)?;
    if reset {
        prepare_usage_reset(&store)?;
        if json_out {
            eprintln!("Reset usage checkpoints and daily totals.");
        } else {
            println!("Reset usage checkpoints and daily totals.");
        }
    }
    let summary = scan_all_profiles(&cfg, &store)?;
    let daily = store.list_usage_daily(14)?;
    let quotas = if include_quotas {
        fetch_live_quotas(&cfg, &store)
    } else {
        Vec::new()
    };
    let analytics = compute_usage_analytics(&cfg, &daily, &quotas);

    if json_out {
        let recommended: serde_json::Map<String, serde_json::Value> = ["codex", "claude", "agy"]
            .iter()
            .filter_map(|prov| {
                recommend_next_profile_guarded(prov, &cfg.profiles, &quotas, &analytics.profiles)
                    .map(|p| ((*prov).to_string(), serde_json::json!(p.name)))
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "summary": summary,
                "daily": daily,
                "quotas": quotas,
                "recommended_profiles": recommended,
                "analytics": analytics,
            }))?
        );
        return Ok(());
    }

    let cache_hit_str = analytics
        .cache_hit_ratio
        .map(|r| format!("{:.1}%", r * 100.0))
        .unwrap_or_else(|| "n/a".to_string());
    println!(
        "Scanned {} file(s) ({} new lines) | Total new tokens: in={} out={} cache_r={}",
        summary.files_scanned,
        summary.lines_processed,
        summary.input_tokens,
        summary.output_tokens,
        summary.cache_read_tokens
    );
    println!(
        "Today's fresh tokens: {} | Cache Hit: {}",
        analytics.today_tokens, cache_hit_str
    );
    if !daily.is_empty() {
        println!("\n14-Day Daily Usage (SQLite WAL):");
        for row in daily.iter().take(20) {
            println!(
                "  {}  {:<16} in={:<9} out={:<8} cache_r={}",
                row.day, row.profile, row.input_tokens, row.output_tokens, row.cache_read_tokens
            );
        }
    }
    if include_quotas {
        println!("\nLive Quotas:");
        if quotas.is_empty() {
            println!("  (no live quotas available)");
        } else {
            for q in &quotas {
                let guardrail = match q.guardrail {
                    GuardrailLevel::Ok => "ok",
                    GuardrailLevel::Warn => "warn",
                    GuardrailLevel::Pause => "pause",
                };
                let stale = if q.stale { "  [stale]" } else { "" };
                println!(
                    "  {:<16} {:<10} {:>5.1}%  [{}]{}  src={}",
                    q.profile, q.window_name, q.used_percent, guardrail, stale, q.source
                );
            }
            for prov in ["codex", "claude", "agy"] {
                if let Some(rec) = recommend_next_profile_guarded(
                    prov,
                    &cfg.profiles,
                    &quotas,
                    &analytics.profiles,
                ) {
                    println!("Recommended {prov} profile: {}", rec.name);
                }
            }
        }
    }
    Ok(())
}

fn cmd_chat(
    config_override: Option<&Path>,
    profile_name: &str,
    limit: usize,
    json_out: bool,
) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let prof = cfg
        .profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(profile_name))
        .ok_or_else(|| anyhow!("unknown profile '{profile_name}'"))?;
    let home = prof
        .home
        .as_deref()
        .map(expand_tilde)
        .ok_or_else(|| anyhow!("profile '{profile_name}' has no configured home dir"))?;
    let entries = read_recent_transcript(&home, &prof.provider, limit)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        println!("No transcript entries found in {}", home.display());
        return Ok(());
    }
    for e in entries {
        match e {
            t0_agents::TranscriptEntry::User { text } => println!("you > {text}"),
            t0_agents::TranscriptEntry::Assistant { text } => println!("ai  > {text}"),
            t0_agents::TranscriptEntry::ToolCall {
                name, summary, ok, ..
            } => {
                let mark = if ok { "ok" } else { "err" };
                println!("  [{mark}] {name}: {summary}");
            }
            t0_agents::TranscriptEntry::Question { text, options } => {
                println!("  [?] {text} ({})", options.join(" | "));
            }
        }
    }
    Ok(())
}

fn cmd_orch(
    config_override: Option<&Path>,
    host_name: Option<&str>,
    action: OrchAction,
) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    if let Some(remote) = host_name {
        if let OrchAction::Runs { json } = action {
            let val = host::fetch_remote_json(&cfg, remote, "/api/orch")?;
            let runs = &val["runs"];
            if json {
                println!("{}", serde_json::to_string_pretty(runs)?);
            } else if let Some(arr) = runs.as_array() {
                for r in arr {
                    println!(
                        "{:<12} {:<10} {} — {}",
                        r["id"].as_str().unwrap_or("?"),
                        r["status"].as_str().unwrap_or("?"),
                        r["name"].as_str().unwrap_or(""),
                        r["objective"].as_str().unwrap_or("")
                    );
                }
            }
            return Ok(());
        }
        anyhow::bail!(
            "--host is currently supported for `t0 orch runs`, `t0 panes`, and `t0 usage`"
        );
    }

    let store = open_store(&cfg)?;
    let backend = detect_backend(&cfg.general.terminal);
    let engine = OrchEngine::new(&store, backend.as_ref());

    match action {
        OrchAction::RunCreate {
            id,
            name,
            objective,
        } => {
            let run = engine.create_run(&id, &name, &objective)?;
            println!("{}", serde_json::to_string_pretty(&run)?);
        }
        OrchAction::Runs { json } => {
            let runs = store.list_runs()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
            } else {
                for r in runs {
                    println!("{:<12} {:<10} {} — {}", r.id, r.status, r.name, r.objective);
                }
            }
        }
        OrchAction::TaskCreate {
            id,
            run,
            name,
            spec,
            deps,
            parent,
            role,
            verify_cmd,
            spec_file,
        } => {
            let dep_vec: Vec<String> = deps
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let task = engine.add_task_extended(
                &id,
                &run,
                &name,
                &spec,
                &dep_vec,
                parent.as_deref(),
                role.as_deref(),
                verify_cmd.as_deref(),
                spec_file.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&task)?);
        }
        OrchAction::Tasks { run, json } => {
            let tasks = store.list_tasks(&run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
            } else {
                for t in tasks {
                    println!(
                        "{:<12} {:<10} {:<18} deps={:?}",
                        t.id, t.status, t.name, t.deps
                    );
                }
            }
        }
        OrchAction::Spawn {
            task,
            profile,
            repo,
            worktree,
            lease_secs,
            access,
            model,
            effort,
            parent_dispatch,
            ignore_quota,
        } => {
            let prof = cfg
                .profiles
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(&profile))
                .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?
                .clone();
            daemon::enforce_profile_guardrail(&cfg, &store, &prof, false, ignore_quota)
                .map_err(|e| with_ignore_quota_hint(e, ignore_quota))?;
            let access_mode = access.as_deref().map(AccessMode::from_str).transpose()?;
            let repo_root = repo
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let res = engine.spawn_worker(&SpawnWorkerRequest {
                task_id: task,
                profile: prof,
                repo_root,
                use_worktree: worktree,
                lease_secs,
                split_dir: Some(SplitDirection::Right),
                access_mode,
                model,
                effort,
                parent_dispatch_id: parent_dispatch,
            })?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        OrchAction::Ask {
            run,
            task,
            question,
            options,
        } => {
            let opts = options.map(|o| {
                o.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
            });
            let id = engine.ask(&run, task.as_deref(), &question, opts.as_deref())?;
            println!("{{\"message_id\":{id}}}");
        }
        OrchAction::Reply {
            run,
            id,
            body,
            wake,
        } => {
            let (msg_id, woke) = engine.reply_and_wake(&run, None, id, &body, wake)?;
            println!("{{\"message_id\":{msg_id},\"woke\":{woke}}}");
        }
        OrchAction::Deny { pane, reason } => {
            t0_server::validate_safe_id(&pane)?;
            engine.deny_pane(&pane, reason.as_deref())?;
            println!(
                "{}",
                serde_json::json!({ "ok": true, "pane": pane, "reason": reason })
            );
        }
        OrchAction::WorkerRead { dispatch, lines } => {
            let text = engine.worker_read(&dispatch, lines)?;
            print!("{text}");
        }
        OrchAction::WorkerStop { dispatch } => {
            engine.worker_stop(&dispatch)?;
            println!(
                "{}",
                serde_json::json!({ "ok": true, "dispatch": dispatch, "status": "stopped" })
            );
        }
        OrchAction::WorkerRelease {
            dispatch,
            repo,
            force,
        } => {
            let repo_root = repo
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            engine.worker_release(&dispatch, &repo_root, force)?;
            println!(
                "{}",
                serde_json::json!({ "ok": true, "dispatch": dispatch, "status": "released" })
            );
        }
        OrchAction::LeaseRenew {
            task,
            dispatch,
            lease_secs,
        } => {
            let renewed = engine.lease_renew(&task, &dispatch, lease_secs)?;
            println!(
                "{}",
                serde_json::json!({ "renewed": renewed, "task": task, "dispatch": dispatch })
            );
        }
        OrchAction::Fanout {
            run,
            profile,
            repo,
            worktree,
            max_workers,
            access,
            model,
            effort,
            lease_secs,
            ignore_quota,
        } => {
            let prof = cfg
                .profiles
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(&profile))
                .ok_or_else(|| anyhow!("unknown profile '{profile}'"))?;
            daemon::enforce_profile_guardrail(&cfg, &store, prof, false, ignore_quota)
                .map_err(|e| with_ignore_quota_hint(e, ignore_quota))?;
            let access_mode = access.as_deref().map(AccessMode::from_str).transpose()?;
            let repo_root = repo
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let spawned = engine.fanout_ready(
                &run,
                prof,
                &repo_root,
                worktree,
                max_workers,
                access_mode,
                model.as_deref(),
                effort.as_deref(),
                lease_secs,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "spawned": spawned }))?
            );
        }
        OrchAction::ReviewLoop {
            run,
            name,
            spec,
            spec_file,
            verify_cmd,
            rounds,
        } => {
            let tasks = engine.create_review_loop(
                &run,
                &name,
                &spec,
                spec_file.as_deref(),
                verify_cmd.as_deref(),
                rounds,
            )?;
            println!("{}", serde_json::to_string_pretty(&tasks)?);
        }
        OrchAction::Diff {
            dispatch,
            max_bytes,
        } => {
            t0_orch::validate_safe_identifier(&dispatch)?;
            let Some(rec) = store.get_dispatch(&dispatch)? else {
                anyhow::bail!("dispatch '{dispatch}' not found");
            };
            let wt = rec
                .worktree_path
                .as_deref()
                .ok_or_else(|| anyhow!("dispatch '{dispatch}' has no worktree_path"))?;
            let diff = t0_orch::diff_worktree(Path::new(wt), max_bytes)?;
            let comments = store.list_review_comments(&dispatch)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dispatch_id": dispatch,
                    "branch": rec.branch,
                    "status_short": diff.status_short,
                    "diff": diff.diff,
                    "truncated": diff.truncated,
                    "comments": comments,
                }))?
            );
        }
        OrchAction::Comment {
            dispatch,
            file,
            line,
            severity,
            body,
            send,
        } => {
            let rec = engine.comment_dispatch(&dispatch, &file, line, &severity, &body, send)?;
            println!("{}", serde_json::to_string_pretty(&rec)?);
        }
        OrchAction::Verify { task, workdir } => {
            let dir = workdir
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let (passed, output) = engine.verify_task(&task, &dir)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "task_id": task,
                    "passed": passed,
                    "output": output,
                }))?
            );
            if !passed {
                anyhow::bail!("verification failed for task '{task}'");
            }
        }
        OrchAction::Worktree { action } => match action {
            WorktreeAction::List { repo, json } => {
                let repo_root = repo
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let items = t0_orch::list_worktrees(&repo_root)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&items)?);
                } else if items.is_empty() {
                    println!("No .t0-worktrees found in {}", repo_root.display());
                } else {
                    for w in items {
                        println!(
                            "{:<24} branch={:<24} dirty={} path={}",
                            w.name,
                            w.branch.as_deref().unwrap_or("-"),
                            w.dirty,
                            w.path
                        );
                    }
                }
            }
            WorktreeAction::Sweep { repo, run } => {
                t0_orch::validate_safe_identifier(&run)?;
                let repo_root = repo
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let dispatches = store.list_dispatches(&run)?;
                let eligible: Vec<String> = dispatches
                    .into_iter()
                    .filter(|d| {
                        d.worktree_path.is_some()
                            && matches!(
                                d.status.as_str(),
                                "completed" | "failed" | "stopped" | "released"
                            )
                    })
                    .map(|d| d.id)
                    .collect();
                let removed = t0_orch::sweep_clean_worktrees(&repo_root, &eligible)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "removed": removed }))?
                );
            }
        },
        OrchAction::Done {
            task,
            dispatch,
            ok,
            summary,
        } => {
            let promoted = engine.done(&task, &dispatch, ok, &summary)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "settled": task,
                    "promoted": promoted
                }))?
            );
        }
        OrchAction::GateCreate {
            id,
            run,
            task,
            question,
            options,
        } => {
            let opts: Vec<String> = options
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let g = engine.gate_create(&id, &run, task.as_deref(), &question, &opts)?;
            println!("{}", serde_json::to_string_pretty(&g)?);
        }
        OrchAction::GateResolve { id, resolution } => {
            let g = engine.gate_resolve(&id, &resolution)?;
            println!("{}", serde_json::to_string_pretty(&g)?);
        }
        OrchAction::Messages { run, json } => {
            let msgs = store.list_messages(&run, false)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&msgs)?);
            } else if msgs.is_empty() {
                println!("No messages for run '{run}'.");
            } else {
                for m in msgs {
                    let task = m.task_id.as_deref().unwrap_or("-");
                    let reply_tag = m.reply_to.map(|r| format!(" ->#{r}")).unwrap_or_default();
                    let state = if m.consumed { "read" } else { "new" };
                    println!(
                        "#{:<4} {:<6} task={:<12} [{}]{} {}",
                        m.id, m.kind, task, state, reply_tag, m.body
                    );
                }
            }
        }
        OrchAction::Dispatches { run, json } => {
            let dispatches = store.list_dispatches(&run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&dispatches)?);
            } else if dispatches.is_empty() {
                println!("No dispatches for run '{run}'.");
            } else {
                for d in dispatches {
                    println!(
                        "{:<24} task={:<12} profile={:<14} pane={} branch={} status={}",
                        d.id,
                        d.task_id,
                        d.profile,
                        d.pane_id.as_deref().unwrap_or("-"),
                        d.branch.as_deref().unwrap_or("-"),
                        d.status
                    );
                }
            }
        }
    }
    Ok(())
}

fn cmd_bot(config_override: Option<&Path>, action: BotAction) -> Result<()> {
    let dir = default_bots_dir();
    match action {
        BotAction::List { json } => {
            let bots = discover_bots(&dir)?;
            if json {
                let items: Vec<_> = bots
                    .iter()
                    .map(|b| {
                        serde_json::json!({
                            "name": b.config.name,
                            "profile": b.config.profile,
                            "schedule": b.config.schedule,
                            "enabled": b.config.enabled,
                            "headless": b.config.headless,
                            "access_mode": b.config.access_mode,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if bots.is_empty() {
                println!(
                    "No bots found in {}. Run `t0 bot init <name>`.",
                    dir.display()
                );
            } else {
                for b in bots {
                    println!(
                        "{:<18} profile={:<14} enabled={} schedule={}",
                        b.config.name,
                        b.config.profile,
                        b.config.enabled,
                        b.config.schedule.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        BotAction::Init { name, profile } => {
            let created = init_sample_bot(&dir, &name, &profile)?;
            println!("Created bot '{}' at {}", name, created.display());
            println!("Edit SOUL.md, MEMORY.md, and bot.toml inside that folder.");
        }
        BotAction::Run {
            name,
            message,
            ignore_quota,
        } => {
            let (cfg, _) = T0Config::load_or_discover(config_override)?;
            let store = Arc::new(open_store(&cfg)?);
            let backend: Arc<dyn t0_terminal::TerminalBackend> =
                Arc::from(detect_backend(&cfg.general.terminal));
            let bridge = daemon::FullDaemonBridge::new(backend, store, cfg);
            let res = bridge
                .execute_bot_with_quota(&name, "manual", None, message.as_deref(), ignore_quota)
                .map_err(|e| with_ignore_quota_hint(e, ignore_quota))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        BotAction::Runs { bot, limit, json } => {
            let (cfg, _) = T0Config::load_or_discover(config_override)?;
            let store = open_store(&cfg)?;
            let runs = store.list_bot_runs(bot.as_deref(), limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
            } else if runs.is_empty() {
                println!("No bot runs recorded.");
            } else {
                for r in runs {
                    println!(
                        "#{:<4} {:<16} {:<8} {:<10} pane={} {}",
                        r.id,
                        r.bot_name,
                        r.trigger,
                        r.status,
                        r.pane_id.as_deref().unwrap_or("-"),
                        r.summary.as_deref().unwrap_or("")
                    );
                }
            }
        }
    }
    Ok(())
}

fn load_pane_states(cfg: &T0Config) -> Vec<PaneStateRecord> {
    let db_path = expand_tilde(&cfg.general.db_path);
    if !db_path.exists() {
        return Vec::new();
    }
    Store::open(&db_path)
        .and_then(|s| s.list_pane_states())
        .unwrap_or_default()
}

fn merge_pane_states(panes: &mut [PaneInfo], states: &[PaneStateRecord]) {
    let state_map: HashMap<&str, &PaneStateRecord> =
        states.iter().map(|s| (s.pane_id.as_str(), s)).collect();
    for pane in panes {
        if matches!(pane.kind, PaneKind::Sidebar | PaneKind::Agent(_)) {
            continue;
        }
        if let Some(st) = state_map.get(pane.pane_id.as_str())
            && matches!(
                st.state.as_str(),
                "working" | "waiting_approval" | "waiting_question"
            )
        {
            let label = st
                .provider
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| st.profile.clone().filter(|s| !s.trim().is_empty()))
                .unwrap_or_else(|| "agent".to_string());
            pane.kind = PaneKind::Agent(label);
        }
    }
}

fn cmd_panes(config_override: Option<&Path>, host_name: Option<&str>, json: bool) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    if let Some(remote) = host_name {
        let val = host::fetch_remote_json(&cfg, remote, "/api/panes")?;
        let panes = &val["panes"];
        if json {
            println!("{}", serde_json::to_string_pretty(panes)?);
            return Ok(());
        }
        if let Some(arr) = panes.as_array() {
            if arr.is_empty() {
                println!("No panes reported by host '{remote}'.");
                return Ok(());
            }
            for p in arr {
                println!(
                    "#{:<4} {:<8} {:<14} {}",
                    p["pane_id"].as_str().unwrap_or("?"),
                    p["status"].as_str().unwrap_or("?"),
                    p["project"].as_str().unwrap_or("~"),
                    p["title"].as_str().unwrap_or("")
                );
            }
        }
        return Ok(());
    }
    let backend = detect_backend(&cfg.general.terminal);
    let mut panes = backend.list_panes()?;
    let states = load_pane_states(&cfg);
    merge_pane_states(&mut panes, &states);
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

fn cmd_status(config_override: Option<&Path>, bar: bool) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let mut panes = backend.list_panes().unwrap_or_default();
    let states = load_pane_states(&cfg);
    merge_pane_states(&mut panes, &states);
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

fn cmd_info(config_override: Option<&Path>) -> Result<()> {
    let (cfg, path) = T0Config::load_or_discover(config_override)?;
    let backend = detect_backend(&cfg.general.terminal);
    let caps = backend.capabilities();
    println!("Terminal Zero (t0) v{}", env!("CARGO_PKG_VERSION"));
    println!("  config   : {} (exists={})", path.display(), path.exists());
    println!(
        "  database : {}",
        expand_tilde(&cfg.general.db_path).display()
    );
    println!("  adapter  : {}", backend.name());
    println!(
        "  caps     : list={} spawn={} read={} send={} focus={} kill={}",
        caps.can_list, caps.can_spawn, caps.can_read, caps.can_send, caps.can_focus, caps.can_kill
    );
    println!("  profiles : {}", cfg.profiles.len());
    println!(
        "  tailscale: {}",
        tailscale_ip().unwrap_or_else(|| "none".into())
    );
    Ok(())
}

fn cmd_mcp(config_override: Option<&Path>, access: &str) -> Result<()> {
    let access_mode = AccessMode::from_str(access)?;
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    let store = Arc::new(open_store(&cfg)?);
    let backend: Arc<dyn t0_terminal::TerminalBackend> =
        Arc::from(detect_backend(&cfg.general.terminal));
    let bridge: Arc<dyn DaemonBridge> =
        Arc::new(daemon::FullDaemonBridge::new(backend, store, cfg));
    mcp_stdio::run_mcp_stdio(bridge, access_mode)
}

fn cmd_host(config_override: Option<&Path>, action: HostAction) -> Result<()> {
    let (mut cfg, path) = T0Config::load_or_discover(config_override)?;
    match action {
        HostAction::List { json } => host::cmd_host_list(&cfg, json),
        HostAction::Add {
            name,
            url,
            token_env,
            ssh,
        } => host::cmd_host_add(&mut cfg, &path, &name, &url, &token_env, ssh),
        HostAction::Ping { name } => host::cmd_host_ping(&cfg, &name),
    }
}

fn cmd_browser(config_override: Option<&Path>, action: BrowserAction) -> Result<()> {
    let (cfg, _) = T0Config::load_or_discover(config_override)?;
    match action {
        BrowserAction::Inspect {
            url,
            screenshot,
            pane,
        } => {
            let backend = pane.as_ref().map(|_| detect_backend(&cfg.general.terminal));
            browser::cmd_browser_inspect(
                backend.as_deref(),
                &url,
                screenshot.as_deref(),
                pane.as_deref(),
            )
        }
    }
}

fn prepare_usage_reset(store: &Store) -> Result<()> {
    // Validate accounting version before wiping data so a newer DB schema is never cleared.
    store
        .migrate_usage_accounting_version(2)
        .map_err(|e| anyhow!("cannot reset usage: {e}"))?;
    store.reset_usage()?;
    store.set_meta("usage_rebuild_complete", "0")?;
    Ok(())
}

fn with_ignore_quota_hint(err: anyhow::Error, ignore_quota: bool) -> anyhow::Error {
    if !ignore_quota && daemon::is_guardrail_pause_error(&err) {
        anyhow!("{err} (re-run with --ignore-quota to override)")
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pane(id: &str, kind: PaneKind) -> PaneInfo {
        PaneInfo {
            pane_id: id.to_string(),
            tab_id: "0".to_string(),
            window_id: "0".to_string(),
            title: "pwsh".to_string(),
            cwd: None,
            cols: 80,
            rows: 24,
            is_active: false,
            kind,
        }
    }

    fn mk_state(
        id: &str,
        state: &str,
        provider: Option<&str>,
        profile: Option<&str>,
    ) -> PaneStateRecord {
        PaneStateRecord {
            pane_id: id.to_string(),
            profile: profile.map(str::to_string),
            provider: provider.map(str::to_string),
            cwd: None,
            state: state.to_string(),
            reason: None,
            session_file: None,
            updated_at: 100,
        }
    }

    #[test]
    fn merge_pane_states_promotes_active_hook_panes_without_clobbering_sidebar_or_idle() {
        let mut panes = vec![
            mk_pane("1", PaneKind::Sidebar),
            mk_pane("2", PaneKind::IdleShell),
            mk_pane("3", PaneKind::BusyShell),
            mk_pane("4", PaneKind::IdleShell),
            mk_pane("5", PaneKind::Agent("codex".into())),
        ];
        let states = vec![
            mk_state("1", "working", Some("claude"), None),
            mk_state("2", "waiting_approval", Some("claude"), Some("claude-work")),
            mk_state("3", "working", None, Some("codex-plus")),
            mk_state("4", "done", Some("claude"), None),
            mk_state("5", "idle", Some("codex"), None),
        ];

        merge_pane_states(&mut panes, &states);

        assert_eq!(panes[0].kind, PaneKind::Sidebar);
        assert_eq!(panes[1].kind, PaneKind::Agent("claude".into()));
        assert_eq!(panes[2].kind, PaneKind::Agent("codex-plus".into()));
        assert_eq!(panes[3].kind, PaneKind::IdleShell);
        assert_eq!(panes[4].kind, PaneKind::Agent("codex".into()));
    }

    #[test]
    fn prepare_usage_reset_refuses_future_version_without_wiping() {
        let store = Store::open_in_memory().unwrap();
        store.set_meta("usage_accounting_version", "99").unwrap();
        store
            .add_usage_daily("2026-12-29", "claude-work", "claude", 500, 100, 0, 0)
            .unwrap();
        store
            .upsert_checkpoint(&t0_store::UsageCheckpoint {
                file_path: "/tmp/session.jsonl".into(),
                profile: "claude-work".into(),
                provider: "claude".into(),
                byte_offset: 123,
                mtime_secs: 456,
            })
            .unwrap();

        let err = prepare_usage_reset(&store).unwrap_err();
        assert!(
            err.to_string().contains("cannot reset usage"),
            "unexpected error: {err}"
        );
        // Existing usage_daily and usage_checkpoints MUST remain intact on downgrade refusal.
        assert_eq!(store.list_usage_daily(14).unwrap().len(), 1);
        assert!(
            store
                .get_checkpoint("/tmp/session.jsonl")
                .unwrap()
                .is_some()
        );

        // On version 2, prepare_usage_reset clears usage and marks rebuild incomplete until scan finishes.
        store.set_meta("usage_accounting_version", "2").unwrap();
        prepare_usage_reset(&store).unwrap();
        assert!(store.list_usage_daily(14).unwrap().is_empty());
        assert!(
            store
                .get_checkpoint("/tmp/session.jsonl")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get_meta("usage_rebuild_complete").unwrap().as_deref(),
            Some("0")
        );
    }

    #[test]
    fn ignore_quota_hint_only_on_guardrail_pause() {
        let pause_err = anyhow::Error::new(daemon::GuardrailPauseError("budget exhausted".into()));
        let hinted = with_ignore_quota_hint(pause_err, false);
        assert!(hinted.to_string().contains("--ignore-quota"));

        let pause_err2 = anyhow::Error::new(daemon::GuardrailPauseError("budget exhausted".into()));
        let already_ignored = with_ignore_quota_hint(pause_err2, true);
        assert!(!already_ignored.to_string().contains("--ignore-quota"));

        let db_err = anyhow!("guardrail check failed: SQLite disk I/O error");
        assert!(
            !with_ignore_quota_hint(db_err, false)
                .to_string()
                .contains("--ignore-quota")
        );

        let version_err = anyhow!("refusing destructive usage accounting downgrade");
        assert!(
            !with_ignore_quota_hint(version_err, false)
                .to_string()
                .contains("--ignore-quota")
        );
    }
}

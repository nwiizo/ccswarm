use clap::Parser;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use ccswarm::cli::{Cli, CliRunner};

/// Exit code for a run stopped by SIGINT (128 + signal number 2).
const INTERRUPTED_EXIT_CODE: u8 = 130;

/// How long an interrupted run may take to drop its state. Dropping closes
/// Herdr tabs (stopping their providers) and removes temporary run
/// directories; the bound covers a task blocked in a synchronous stdin read,
/// which cannot observe cancellation.
const INTERRUPT_CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

fn main() -> std::process::ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Failed to start the async runtime: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let exit_code = runtime.block_on(run_until_interrupted());
    // Cancel tasks that are still spawned so their Drop guards run too.
    runtime.shutdown_timeout(INTERRUPT_CLEANUP_GRACE);
    // Flush buffered OTel spans before the process exits — the batch exporter
    // would otherwise silently drop them for short-lived invocations.
    shutdown_otel();
    std::process::ExitCode::from(exit_code)
}

/// Run the CLI until it finishes or SIGINT arrives.
///
/// The CLI runs as its own task so Ctrl-C is observed even while it blocks a
/// worker thread (for example on a `[y/N]` prompt). On SIGINT the task is
/// aborted, which drops its future: `OpenTab` closes the stage's Herdr tab and
/// `RunDir` removes its temporary directory, as the Herdr integration
/// contract requires for cancellation.
async fn run_until_interrupted() -> u8 {
    let mut cli = tokio::spawn(run_main());
    let interrupted = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            // Without a handler SIGINT keeps its default action, so never
            // treat a registration failure as an interruption.
            eprintln!("Failed to listen for Ctrl-C: {e}");
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        joined = &mut cli => match joined {
            Ok(code) => code,
            Err(e) if e.is_panic() => 101,
            Err(_) => 1,
        },
        () = interrupted => {
            eprintln!("\nInterrupted; stopping the current run...");
            cli.abort();
            if tokio::time::timeout(INTERRUPT_CLEANUP_GRACE, cli).await.is_err() {
                eprintln!("Cleanup did not finish within {INTERRUPT_CLEANUP_GRACE:?}");
            }
            INTERRUPTED_EXIT_CODE
        }
    }
}

async fn run_main() -> u8 {
    // Check if first arg looks like a task (not a subcommand or flag)
    let args: Vec<String> = std::env::args().collect();
    let is_direct_task = args.len() >= 2
        && !args[1].starts_with('-')
        && !is_known_subcommand(&args[1])
        && !looks_like_subcommand(&args[1]);

    if args.len() == 1 {
        // Interactive mode: ccswarm (no args)
        init_logging(false, "text");
        if let Err(e) = run_interactive().await {
            display_error(&e, false);
            return 1;
        }
        return 0;
    }

    if is_direct_task {
        // Direct task mode: ccswarm "タスクを書くだけ"
        init_logging(false, "text");
        let task = args[1..].join(" ");
        if let Err(e) = run_direct_task(&task).await {
            display_error(&e, false);
            return 1;
        }
        return 0;
    }

    let cli = Cli::parse();

    init_logging(cli.verbose, &cli.log_format);

    if let Err(e) = run_cli(&cli).await {
        display_error(&e, cli.verbose);
        return 1;
    }
    0
}

fn is_known_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "doctor"
            | "help"
            | "init"
            | "task"
            | "agents"
            | "agent-gen"
            | "worktree"
            | "logs"
            | "config"
            | "interactive"
            | "pipeline"
            | "health"
            | "quickstart"
            | "flow"
            | "repertoire"
            | "lab"
            | "harness"
            | "approve"
            | "session"
            | "run"
            | "facets"
            | "queue"
            | "auto"
            | "undo"
            | "replay"
            | "cost"
            | "tail"
            | "scaffold"
    )
}

/// Detect if a single argument looks like a CLI subcommand attempt rather than
/// a natural language task description. Command-like strings are all-lowercase
/// with optional dashes/underscores (e.g., "invalid-command", "my_cmd").
/// Natural language tasks typically contain uppercase letters, spaces, or
/// non-ASCII characters (e.g., "Fix the bug", "Snakeゲームを作って").
fn looks_like_subcommand(arg: &str) -> bool {
    // Multiple args joined by shell means it's clearly a task description
    // (this function is only called for args[1], but we check anyway)
    if arg.contains(' ') {
        return false;
    }

    // If it contains uppercase, digits at start, or non-ASCII, it's likely a task
    // Command names are typically: lowercase letters, dashes, underscores
    !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_')
}

fn init_logging(verbose: bool, format: &str) {
    let log_level = if verbose {
        tracing::Level::DEBUG
    } else {
        tracing::Level::INFO
    };
    let filter_layer =
        tracing_subscriber::EnvFilter::from_default_env().add_directive(log_level.into());

    match format {
        "ndjson" | "json" => {
            let json_layer = tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::stderr)
                .with_target(true)
                .with_thread_ids(false)
                .with_file(false)
                .with_line_number(false);
            tracing_subscriber::registry()
                .with(filter_layer)
                .with(json_layer)
                .with(otel_layer())
                .init();
        }
        _ => {
            let fmt_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(false)
                .compact();
            tracing_subscriber::registry()
                .with(filter_layer)
                .with(fmt_layer)
                .with(otel_layer())
                .init();
        }
    }
}

/// OTLP span export layer. Built only with `--features otel`, and active only
/// when `OTEL_EXPORTER_OTLP_ENDPOINT` is set — so the feature can ship in a
/// binary without affecting runs that don't opt in.
/// The active tracer provider, kept so `shutdown_otel` can flush the batch
/// exporter at process exit.
#[cfg(feature = "otel")]
static OTEL_PROVIDER: std::sync::OnceLock<opentelemetry_sdk::trace::SdkTracerProvider> =
    std::sync::OnceLock::new();

#[cfg(feature = "otel")]
fn otel_layer<S>() -> Option<impl tracing_subscriber::Layer<S>>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    use opentelemetry::trace::TracerProvider as _;

    if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_err() {
        return None;
    }
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build()
        .map_err(|e| eprintln!("otel: failed to build OTLP exporter: {e}"))
        .ok()?;
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .build();
    let tracer = provider.tracer("ccswarm");
    opentelemetry::global::set_tracer_provider(provider.clone());
    let _ = OTEL_PROVIDER.set(provider);
    Some(tracing_opentelemetry::layer().with_tracer(tracer))
}

#[cfg(feature = "otel")]
fn shutdown_otel() {
    if let Some(provider) = OTEL_PROVIDER.get()
        && let Err(e) = provider.shutdown()
    {
        eprintln!("otel: failed to flush spans on shutdown: {e}");
    }
}

#[cfg(not(feature = "otel"))]
fn otel_layer() -> Option<tracing_subscriber::layer::Identity> {
    None
}

#[cfg(not(feature = "otel"))]
fn shutdown_otel() {}

/// Interactive mode: `ccswarm` with no arguments
/// Asks what to build, then runs the full pipeline with OK/NG flow.
async fn run_interactive() -> anyhow::Result<()> {
    use colored::Colorize;

    eprintln!("{}", "ccswarm".bright_cyan().bold());
    eprintln!();
    eprint!("What do you want to build? > ");
    let _ = std::io::Write::flush(&mut std::io::stderr());

    let mut task = String::new();
    std::io::stdin().read_line(&mut task)?;
    let task = task.trim();

    if task.is_empty() {
        eprintln!("No task specified. Exiting.");
        return Ok(());
    }

    run_direct_task(task).await
}

/// Direct task mode: `ccswarm "Snakeゲームを作って"`
/// Auto-detects new project vs existing, runs full pipeline with OK/NG flow.
async fn run_direct_task(task: &str) -> anyhow::Result<()> {
    use ccswarm::cli::CliRunner;
    use std::path::PathBuf;

    let repo = PathBuf::from(".");
    let is_new_project = !repo.join("package.json").exists()
        && !repo.join("Cargo.toml").exists()
        && !repo.join("go.mod").exists()
        && !repo.join("pyproject.toml").exists()
        && !repo.join("index.html").exists();

    if is_new_project {
        // New project: scaffold first
        eprintln!(
            "{}",
            colored::Colorize::bright_cyan(colored::Colorize::bold("ccswarm"))
        );
        eprintln!();

        // Initialize project files
        if !repo.join(".git").exists() {
            let _ = tokio::process::Command::new("git")
                .arg("init")
                .output()
                .await;
            let _ = tokio::process::Command::new("git")
                .args(["config", "user.email", "ccswarm@local"])
                .output()
                .await;
            let _ = tokio::process::Command::new("git")
                .args(["config", "user.name", "ccswarm"])
                .output()
                .await;
        }
        tokio::fs::write("package.json", "{}\n").await?;
        let _ = tokio::fs::create_dir_all("public").await;
        let _ = tokio::fs::create_dir_all("e2e").await;
        let _ = tokio::process::Command::new("git")
            .args(["add", "-A"])
            .output()
            .await;
        let _ = tokio::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .output()
            .await;
        eprintln!(
            "  {} Project initialized",
            colored::Colorize::bright_green("\u{2713}")
        );
    }

    // Build a minimal Cli for CliRunner
    let cli = Cli::parse_from([
        "ccswarm",
        "--repo",
        ".",
        "pipeline",
        "--task",
        task,
        "--flow",
        "default",
        "--timeout",
        "600",
    ]);
    let runner = CliRunner::new(&cli).await?;

    // Run pipeline with full OK/NG flow
    runner
        .handle_pipeline(
            task, "default", "text", 600, false, None, false, // isolate
            None,  // budget
            None,  // run_budget_tokens
            None,  // model
            false, // auto_commit (ask instead)
            false, // create_pr (ask instead)
            None,  // approval_gate (interactive ask is the gate)
        )
        .await
}

async fn run_cli(cli: &Cli) -> anyhow::Result<()> {
    let runner = CliRunner::new(cli).await?;
    runner.run(&cli.command).await
}

/// Display an error with its causes: on one line by default, so a context
/// such as "Failed to execute flow" never hides the reason, or one cause per
/// line in verbose mode.
fn display_error(error: &anyhow::Error, verbose: bool) {
    if verbose {
        eprintln!("\n{} {}", "Error:".red().bold(), error);
        for cause in error.chain().skip(1) {
            eprintln!("  {} {}", "Caused by:".yellow(), cause);
        }
    } else {
        eprintln!("\n{} {:#}", "Error:".red().bold(), error);
    }
    eprintln!(
        "\n  {} {}",
        "Tip:".cyan().bold(),
        "Run with '--verbose' for more details, or 'ccswarm doctor' for diagnostics.".dimmed()
    );
}

use colored::Colorize;

//! CLI entrypoint for `joomla2static`.

use anyhow::Context;
use clap::Parser;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use joomla2static::cli::{CliArgs, Config};
use joomla2static::reporter::{print_terminal_summary, render_html_from_json_file};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = CliArgs::parse();
    init_tracing(
        args.verbose,
        !args.no_progress && !args.serve && args.render_report.is_none(),
    );

    if let Some(ref json_path) = args.render_report {
        let html_path = render_html_from_json_file(json_path, None)
            .await
            .with_context(|| {
                format!(
                    "failed to render HTML report from '{}'",
                    json_path.display()
                )
            })?;
        println!("Report HTML generato: {}", html_path.display());
        return Ok(());
    }

    if args.serve {
        return joomla2static::server::serve_directory(&args.output, args.port).await;
    }

    let config = Config::try_from(args).context("invalid CLI configuration")?;

    // Wire Ctrl+C to a graceful shutdown channel so partial outputs & reports are saved cleanly.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown_tx.send(true);
        }
    });

    let (_summary, report) = joomla2static::run_with_report(&config, Some(shutdown_rx)).await?;
    print_terminal_summary(&report, config.report_path.as_deref());

    Ok(())
}

fn init_tracing(verbose: bool, progress_bar_active: bool) {
    let default_directive = if verbose {
        "debug"
    } else if progress_bar_active {
        "warn"
    } else {
        "info"
    };

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_directive));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

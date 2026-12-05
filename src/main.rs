//! CLI entrypoint for `joomla2static`.

use std::process::ExitCode;

use anyhow::Context;
use clap::Parser;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use joomla2static::checker::{check_static_site, print_check_report};
use joomla2static::cli::{CliArgs, Config};
use joomla2static::redirects::{fix_redirects_from_report, print_redirect_fix_summary};
use joomla2static::reporter::{print_terminal_summary, render_html_from_json_file};

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = CliArgs::parse();
    let offline_mode = args.serve
        || args.render_report.is_some()
        || (args.url.is_none() && (args.check || args.fix_redirects));
    init_tracing(args.verbose, !args.no_progress && !offline_mode);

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
        return Ok(ExitCode::SUCCESS);
    }

    if args.serve {
        joomla2static::server::serve_directory(&args.output, args.port).await?;
        return Ok(ExitCode::SUCCESS);
    }

    // Offline maintenance mode (--fix-redirects and/or --check without --url).
    if args.url.is_none() && (args.fix_redirects || args.check) {
        if args.fix_redirects {
            let fix_summary = fix_redirects_from_report(
                &args.output,
                args.report.as_deref(),
                args.link_mode,
                !args.no_redirect_stubs,
            )
            .await?;
            print_redirect_fix_summary(&fix_summary, &args.output);
        }

        if args.check {
            let check_report = check_static_site(&args.output, args.report.as_deref()).await?;
            print_check_report(&check_report);
            if !check_report.is_clean() {
                return Ok(ExitCode::FAILURE);
            }
        }

        return Ok(ExitCode::SUCCESS);
    }

    let run_post_check = args.check;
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

    if run_post_check {
        let check_report =
            check_static_site(&config.output_dir, config.report_path.as_deref()).await?;
        print_check_report(&check_report);
        if !check_report.is_clean() {
            return Ok(ExitCode::FAILURE);
        }
    }

    Ok(ExitCode::SUCCESS)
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

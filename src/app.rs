//! Shared CLI application runner powering both `joomla2static` (Joomla profile)
//! and `site2static` (CMS-agnostic vanilla profile).

use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use crate::astro_exporter::{
    AstroExportConfig, export_astro_project, print_astro_export_summary,
};
use crate::checker::{check_static_site, print_check_report};
use crate::cleaner::{
    CleanJoomlaConfig, clean_joomla_artifacts_in_site, print_clean_joomla_summary,
};
use crate::cli::{CliArgs, Config, DynamicPageMapping, LinkMode, SiteCliArgs, SiteProfile};
use crate::converter::{ConvertLinksConfig, convert_site_links, print_convert_links_summary};
use crate::crawler::{AddPagesConfig, add_pages_to_existing_site, print_add_pages_summary};
use crate::forms_api::{ReplaceFormsConfig, print_replace_forms_summary, replace_forms_in_site};
use crate::injector::{InjectConfig, inject_snippets_in_site, print_inject_summary};
use crate::packager::{ZipConfig, package_site_zip, print_zip_summary};
use crate::redirects::{fix_redirects_from_report, print_redirect_fix_summary};
use crate::reporter::{print_terminal_summary, render_html_from_json_file};
use crate::sitemap::{GenerateSitemapConfig, generate_sitemap, print_sitemap_summary};

/// Entrypoint for the `joomla2static` binary (Joomla-tuned defaults).
pub async fn run_joomla_cli() -> anyhow::Result<ExitCode> {
    let args = CliArgs::parse();
    execute_cli(args, SiteProfile::Joomla, "joomla2static").await
}

/// Entrypoint for the `site2static` binary (CMS-agnostic vanilla defaults).
pub async fn run_site_cli() -> anyhow::Result<ExitCode> {
    let args = SiteCliArgs::parse();
    execute_cli(CliArgs::from(args), SiteProfile::Generic, "site2static").await
}

async fn execute_cli(
    args: CliArgs,
    profile: SiteProfile,
    tool_name: &'static str,
) -> anyhow::Result<ExitCode> {
    let has_inject = !args.inject_head.is_empty()
        || !args.inject_body_start.is_empty()
        || !args.inject_body_end.is_empty();
    let run_generate_sitemap = args.generate_sitemap || args.sitemap_base_url.is_some();
    let run_zip = args.zip || args.zip_name.is_some();
    let run_export_astro = args.export_astro.is_some();
    let offline_mode = args.serve
        || args.render_report.is_some()
        || (args.url.is_none()
            && (!args.extra_urls.is_empty()
                || has_inject
                || run_generate_sitemap
                || run_zip
                || run_export_astro
                || args.check
                || args.fix_redirects
                || args.clean_joomla
                || args.convert_links
                || args.replace_forms));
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
        crate::server::serve_directory(&args.output, args.port).await?;
        return Ok(ExitCode::SUCCESS);
    }

    // Post-crawl maintenance mode without --url.
    if args.url.is_none()
        && (!args.extra_urls.is_empty()
            || has_inject
            || run_generate_sitemap
            || run_zip
            || run_export_astro
            || args.fix_redirects
            || args.clean_joomla
            || args.convert_links
            || args.replace_forms
            || args.check)
    {
        let mut had_failure = false;

        if !args.extra_urls.is_empty() {
            let include_defaults = profile == SiteProfile::Joomla && !args.no_default_excludes;
            let exclude_patterns = Config::compile_excludes(&args.excludes, include_defaults)
                .context("invalid exclude pattern")?;
            let add_cfg = AddPagesConfig {
                output_dir: args.output.clone(),
                report_path: args.report.clone(),
                raw_urls: args.extra_urls.clone(),
                link_mode_override: args.link_mode,
                exclude_patterns,
                concurrency: args.concurrency.max(1),
                timeout: Duration::from_secs(args.timeout.max(1)),
                user_agent: args.user_agent.clone(),
                delay: Duration::from_millis(args.delay_ms),
                create_redirect_stubs: !args.no_redirect_stubs,
                default_profile: profile,
                dynamic_page_mapping_override: args.dynamic_pages,
            };
            let add_summary = add_pages_to_existing_site(&add_cfg).await?;
            print_add_pages_summary(&add_summary);
            if !add_summary.failed.is_empty() && add_summary.pages_added.is_empty() {
                had_failure = true;
            }
        }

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

        if args.clean_joomla {
            let clean_cfg = CleanJoomlaConfig {
                output_dir: args.output.clone(),
                report_path: args.report.clone(),
            };
            let clean_summary = clean_joomla_artifacts_in_site(&clean_cfg).await?;
            print_clean_joomla_summary(&clean_summary, &args.output);
        }

        if args.convert_links {
            let convert_cfg = ConvertLinksConfig {
                output_dir: args.output.clone(),
                target_mode: args.link_mode.unwrap_or(LinkMode::RootRelative),
                report_path: args.report.clone(),
            };
            let convert_summary = convert_site_links(&convert_cfg).await?;
            print_convert_links_summary(&convert_summary, &args.output);
        }

        if args.replace_forms {
            let forms_cfg = build_replace_forms_config(&args);
            let forms_summary = replace_forms_in_site(&forms_cfg).await?;
            print_replace_forms_summary(&forms_summary);
        }

        if has_inject {
            let inject_cfg = build_inject_config(&args);
            let inject_summary = inject_snippets_in_site(&inject_cfg).await?;
            print_inject_summary(&inject_summary);
        }

        if run_generate_sitemap {
            let sitemap_cfg = build_generate_sitemap_config(&args)?;
            let sitemap_summary = generate_sitemap(&sitemap_cfg).await?;
            print_sitemap_summary(&sitemap_summary);
        }

        if args.check {
            let check_report = check_static_site(&args.output, args.report.as_deref()).await?;
            print_check_report(&check_report);
            if !check_report.is_clean() {
                had_failure = true;
            }
        }

        if run_zip {
            let zip_cfg = build_zip_config(&args);
            let zip_summary = package_site_zip(&zip_cfg).await?;
            print_zip_summary(&zip_summary);
        }

        if let Some(astro_cfg) = build_astro_export_config(&args) {
            let astro_summary = export_astro_project(&astro_cfg).await?;
            print_astro_export_summary(&astro_summary);
        }

        return Ok(if had_failure {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }

    let run_post_check = args.check;
    let run_post_replace_forms = args.replace_forms;
    let post_forms_cfg = if run_post_replace_forms {
        Some(build_replace_forms_config(&args))
    } else {
        None
    };
    let post_inject_cfg = if has_inject {
        Some(build_inject_config(&args))
    } else {
        None
    };
    let post_sitemap_cfg = if run_generate_sitemap {
        Some(build_generate_sitemap_config(&args)?)
    } else {
        None
    };
    let post_zip_cfg = if run_zip {
        Some(build_zip_config(&args))
    } else {
        None
    };
    let post_astro_cfg = build_astro_export_config(&args);

    let default_dynamic = match profile {
        SiteProfile::Generic => DynamicPageMapping::Html,
        SiteProfile::Joomla => DynamicPageMapping::Preserve,
    };
    let dynamic_override = args.dynamic_pages;
    let mut config = Config::try_from(args).context("invalid CLI configuration")?;
    config.tool_name = tool_name.to_string();
    config.profile = profile;
    config.dynamic_page_mapping = dynamic_override.unwrap_or(default_dynamic);

    // Wire Ctrl+C to a graceful shutdown channel so partial outputs & reports are saved cleanly.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown_tx.send(true);
        }
    });

    let (_summary, report) = crate::run_with_report(&config, Some(shutdown_rx)).await?;
    print_terminal_summary(&report, config.report_path.as_deref());

    if let Some(forms_cfg) = post_forms_cfg {
        let forms_summary = replace_forms_in_site(&forms_cfg).await?;
        print_replace_forms_summary(&forms_summary);
    }

    if let Some(inject_cfg) = post_inject_cfg {
        let inject_summary = inject_snippets_in_site(&inject_cfg).await?;
        print_inject_summary(&inject_summary);
    }

    if let Some(sitemap_cfg) = post_sitemap_cfg {
        let sitemap_summary = generate_sitemap(&sitemap_cfg).await?;
        print_sitemap_summary(&sitemap_summary);
    }

    let mut had_check_failure = false;
    if run_post_check {
        let check_report =
            check_static_site(&config.output_dir, config.report_path.as_deref()).await?;
        print_check_report(&check_report);
        if !check_report.is_clean() {
            had_check_failure = true;
        }
    }

    if let Some(zip_cfg) = post_zip_cfg {
        let zip_summary = package_site_zip(&zip_cfg).await?;
        print_zip_summary(&zip_summary);
    }

    if let Some(astro_cfg) = post_astro_cfg {
        let astro_summary = export_astro_project(&astro_cfg).await?;
        print_astro_export_summary(&astro_summary);
    }

    if had_check_failure {
        return Ok(ExitCode::FAILURE);
    }

    Ok(ExitCode::SUCCESS)
}

fn build_generate_sitemap_config(args: &CliArgs) -> anyhow::Result<GenerateSitemapConfig> {
    let exclude_patterns =
        Config::compile_excludes(&args.excludes, false).context("invalid exclude pattern")?;
    Ok(GenerateSitemapConfig {
        output_dir: args.output.clone(),
        base_url_override: args.sitemap_base_url.clone(),
        fallback_site_url: args.url.clone(),
        report_path: args.report.clone(),
        exclude_patterns,
    })
}

fn build_astro_export_config(args: &CliArgs) -> Option<AstroExportConfig> {
    args.export_astro
        .as_ref()
        .map(|target_dir| AstroExportConfig {
            output_dir: args.output.clone(),
            target_dir: target_dir.clone(),
            blog_index: args.astro_blog.clone(),
            report_path: args.report.clone(),
        })
}

fn build_zip_config(args: &CliArgs) -> ZipConfig {
    ZipConfig {
        output_dir: args.output.clone(),
        zip_name: args.zip_name.clone(),
        report_path: args.report.clone(),
    }
}

fn build_inject_config(args: &CliArgs) -> InjectConfig {
    InjectConfig {
        output_dir: args.output.clone(),
        head_files: args.inject_head.clone(),
        body_start_files: args.inject_body_start.clone(),
        body_end_files: args.inject_body_end.clone(),
    }
}

fn build_replace_forms_config(args: &CliArgs) -> ReplaceFormsConfig {
    let api_key = args
        .forms_api_key
        .clone()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| {
            std::env::var("ECF_API_KEY")
                .ok()
                .filter(|k| !k.trim().is_empty())
        });

    ReplaceFormsConfig {
        output_dir: args.output.clone(),
        report_path: args.report.clone(),
        api_url: args.forms_api_url.clone(),
        api_key,
        status: args.forms_status,
        notify_recipients: args.forms_notify.clone(),
        privacy_url: args.forms_privacy_url.clone(),
        auto_style: !args.no_auto_style,
        dry_run: args.dry_run,
        timeout: Duration::from_secs(args.timeout.max(1)),
    }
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

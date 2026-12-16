//! CLI entrypoint for `site2static` (CMS-agnostic vanilla static site mirror).

use std::process::ExitCode;

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    joomla2static::app::run_site_cli().await
}

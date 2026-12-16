//! CLI entrypoint for `joomla2static`.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    joomla2static::app::run_joomla_cli().await
}

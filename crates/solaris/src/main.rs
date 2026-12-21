//! Solaris process entry point.

mod acp;
mod cli;
mod session_mcp;

fn main() -> anyhow::Result<()> {
    cli::run()
}

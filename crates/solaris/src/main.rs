//! Solaris process entry point.

mod cli;
mod session_mcp;

fn main() -> anyhow::Result<()> {
    cli::run()
}

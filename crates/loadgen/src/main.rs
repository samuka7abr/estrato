use clap::Parser;

mod cli;
mod keys;
mod report;

fn main() -> anyhow::Result<()> {
    let _args = cli::Cli::parse();
    anyhow::bail!("loadgen: not implemented yet (stage 2)")
}

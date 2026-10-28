use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    listen: String,
    #[arg(long)]
    root: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    println!("listen={} root={}", cli.listen, cli.root.display());
}

#![deny(
    clippy::all,
    clippy::pedantic,
    clippy::unwrap_used,
    clippy::expect_used
)]
#![deny(unsafe_code)]
#![warn(clippy::nursery)]

mod docx;
mod embeds;
mod markdown;
mod xml_parser;

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;

#[derive(Parser)]
#[command(name = "docx-to-md", about = "Convert DOCX files to Markdown")]
struct Cli {
    /// Path to the .docx file
    input: PathBuf,

    /// Output directory
    #[arg(short, long, default_value = "output")]
    output: PathBuf,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if !cli.input.exists() {
        anyhow::bail!("Input file does not exist: {}", cli.input.display());
    }

    if cli.input.is_dir() {
        anyhow::bail!("Input is a folder, not a file: {}", cli.input.display());
    }

    // Create nothing on disk before the input opens without errors.
    let assets_dir = cli.output.join("assets");
    let docx = docx::DocxArchive::open(&cli.input)?;
    let (md, warnings) = xml_parser::convert_document(&docx, &assets_dir)?;

    let target = cli.output.join("document.md");
    let replaced = target.exists();
    std::fs::create_dir_all(&cli.output)
        .with_context(|| format!("Failed to create output folder {}", cli.output.display()))?;
    std::fs::write(&target, md).with_context(|| format!("Failed to write {}", target.display()))?;

    for warning in &warnings {
        eprintln!("Warning: {warning}");
    }
    if replaced {
        eprintln!("Replaced an existing file: {}", target.display());
    }
    eprintln!("Done. Output written to {}", target.display());

    Ok(())
}

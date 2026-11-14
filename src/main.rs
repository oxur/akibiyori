use std::path::PathBuf;

use akibiyori::{BuildOptions, GenerationOptions, ShowcaseOptions, ThemePresentation};
use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "akibiyori",
    version,
    about = "Build readable Cobalt sites from OpenAPI contracts and Markdown"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generate Cobalt Markdown, layouts, and data files from a JSON config.
    Generate {
        /// Generator config JSON path.
        #[arg(long)]
        config: PathBuf,
        /// Output source directory; it must be absent or empty.
        #[arg(long)]
        output: PathBuf,
        /// Normalized path prefix such as /docs.
        #[arg(long, default_value = "")]
        base_path: String,
        /// Theme profile presentation (deploy or demo).
        #[arg(long, value_enum)]
        theme_mode: Option<ThemePresentation>,
        /// Optional showcase manifest (requires --showcase-site).
        #[arg(long)]
        showcase_manifest: Option<PathBuf>,
        /// Explicit current site ID from the showcase manifest.
        #[arg(long)]
        showcase_site: Option<String>,
        /// Require the showcase manifest to contain exactly these comma-separated site IDs.
        #[arg(long)]
        showcase_expected_sites: Option<String>,
    },
    /// Generate source, build with Cobalt, and index with Pagefind.
    Build {
        /// Generator config JSON path.
        #[arg(long)]
        config: PathBuf,
        /// Fresh or empty build-root directory.
        #[arg(long)]
        output: PathBuf,
        /// Normalized path prefix such as /docs.
        #[arg(long, default_value = "")]
        base_path: String,
        /// Theme profile presentation (deploy or demo).
        #[arg(long, value_enum)]
        theme_mode: Option<ThemePresentation>,
        /// Explicit Cobalt executable or PATH-resolved command name; omit to use the bundled engine when available.
        #[arg(long, value_parser = OsStringValueParser::new().map(PathBuf::from))]
        cobalt: Option<PathBuf>,
        /// Explicit Pagefind executable or PATH-resolved command name; omit to use the bundled engine when available.
        #[arg(long, value_parser = OsStringValueParser::new().map(PathBuf::from))]
        pagefind: Option<PathBuf>,
        /// Optional showcase manifest (requires --showcase-site).
        #[arg(long)]
        showcase_manifest: Option<PathBuf>,
        /// Explicit current site ID from the showcase manifest.
        #[arg(long)]
        showcase_site: Option<String>,
        /// Require the showcase manifest to contain exactly these comma-separated site IDs.
        #[arg(long)]
        showcase_expected_sites: Option<String>,
    },
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Generate {
            config,
            output,
            base_path,
            theme_mode,
            showcase_manifest,
            showcase_site,
            showcase_expected_sites,
        } => match showcase_options(showcase_manifest, showcase_site) {
            Err(error) => {
                eprintln!("error: {error}");
                std::process::ExitCode::FAILURE
            }
            Ok(showcase) => {
                let generation_options =
                    make_generation_options(theme_mode, showcase, showcase_expected_sites);
                match akibiyori::generate_with_options(
                    &config,
                    &output,
                    &base_path,
                    &generation_options,
                ) {
                    Ok(report) => print_generation(report, "generated"),
                    Err(error) => {
                        eprintln!("error: {error}");
                        std::process::ExitCode::FAILURE
                    }
                }
            }
        },
        Command::Build {
            config,
            output,
            base_path,
            cobalt,
            pagefind,
            theme_mode,
            showcase_manifest,
            showcase_site,
            showcase_expected_sites,
        } => {
            let mut options = BuildOptions::new(config, output);
            options.base_path = base_path;
            options.cobalt = cobalt.unwrap_or_default();
            options.pagefind = pagefind.unwrap_or_default();
            let showcase = match showcase_options(showcase_manifest, showcase_site) {
                Ok(showcase) => showcase,
                Err(error) => {
                    eprintln!("error: {error}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            let generation_options =
                make_generation_options(theme_mode, showcase, showcase_expected_sites);
            let result = akibiyori::build_with_options(&options, &generation_options);
            match result {
                Ok(report) => {
                    println!(
                        "built {} authored pages, {} operation pages, {} model pages",
                        report.generation.authored_pages,
                        report.generation.operation_pages,
                        report.generation.model_pages
                    );
                    println!("Cobalt source: {}", report.source_dir.display());
                    println!("Site root: {}", report.site_root.display());
                    println!("Served directory: {}", report.served_dir.display());
                    for diagnostic in report.generation.diagnostics {
                        eprintln!(
                            "warning: {} at {}: {}",
                            diagnostic.contract, diagnostic.pointer, diagnostic.message
                        );
                    }
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("error: {error}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
    }
}

fn make_generation_options(
    theme_mode: Option<ThemePresentation>,
    showcase: Option<ShowcaseOptions>,
    expected_sites: Option<String>,
) -> GenerationOptions {
    let mut options = GenerationOptions::default();
    if let Some(mode) = theme_mode {
        options = options.with_theme_mode(mode);
    }
    if let Some(showcase) = showcase {
        options = options.with_showcase(showcase);
    }
    if let Some(sites) = expected_sites {
        options =
            options.with_showcase_expected_sites(sites.split(',').map(str::to_owned).collect());
    }
    options
}

fn showcase_options(
    manifest: Option<PathBuf>,
    site: Option<String>,
) -> Result<Option<ShowcaseOptions>, String> {
    match (manifest, site) {
        (None, None) => Ok(None),
        (Some(manifest), Some(site)) => Ok(Some(ShowcaseOptions { manifest, site })),
        _ => Err("--showcase-manifest and --showcase-site must be provided together".to_owned()),
    }
}

fn print_generation(report: akibiyori::GenerationReport, verb: &str) -> std::process::ExitCode {
    println!(
        "{verb} {} authored pages, {} operation pages, {} model pages",
        report.authored_pages, report.operation_pages, report.model_pages
    );
    for diagnostic in report.diagnostics {
        eprintln!(
            "warning: {} at {}: {}",
            diagnostic.contract, diagnostic.pointer, diagnostic.message
        );
    }
    std::process::ExitCode::SUCCESS
}

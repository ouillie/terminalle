use std::env::var;
use std::fs::{copy, create_dir_all, write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

use cargo_metadata::MetadataCommand;
use clap::Parser;

/// Name of the main Terminalle Cargo package.
const TERMINALLE_PACKAGE: &str = "terminalle";

/// Install destination for the terminalle binary.
const BINARY_INSTALL_DESTINATION: &str = "/usr/local/bin";

/// MacOS `Info.plist` file contents for the app bundle.
const MACOS_INFO_PLIST: &str = include_str!("Info.plist");
/// Install destination for the MacOS bundle.
const MACOS_INSTALL_DESTINATION: &str = "/Applications";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Build and install Terminalle artifacts.
#[derive(Parser)]
#[command(version)]
struct Args {
    #[command(subcommand)]
    command: Subcommand,
}

/// Build tasks for Terminalle.
#[derive(clap::Subcommand)]
enum Subcommand {
    /// Build a release app bundle.
    Bundle {
        /// Target platform.
        #[arg(value_enum)]
        platform: Platform,

        /// Install the bundle after building it.
        #[arg(long)]
        install: bool,
    },
}

/// Supported bundle target platforms.
#[derive(Clone, Copy, clap::ValueEnum)]
enum Platform {
    /// macOS .app bundle.
    Macos,
}

fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Subcommand::Bundle { platform, install } => match platform {
            Platform::Macos => bundle_macos(install),
        },
    }
}

fn bundle_macos(install: bool) -> Result<()> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let version = terminalle_version(&root)?;
    let cargo = var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(&root)
        .args(["build", "--package", TERMINALLE_PACKAGE, "--release"])
        .status()?;
    assert!(status.success());

    let app = root.join("target/release/Terminalle.app");
    create_dir_all(app.join("Contents/MacOS"))?;
    write(
        app.join("Contents/Info.plist"),
        MACOS_INFO_PLIST.replace("{{VERSION}}", &version),
    )?;
    copy(
        root.join("target/release/terminalle"),
        app.join("Contents/MacOS/terminalle"),
    )?;
    if install {
        let install_path = PathBuf::from(MACOS_INSTALL_DESTINATION).join(app.file_name().unwrap());
        let status = Command::new("ditto").arg(app).arg(&install_path).status()?;
        assert!(status.success());
        println!("{}", install_path.display());

        let binary_install_path =
            PathBuf::from(BINARY_INSTALL_DESTINATION).join(TERMINALLE_PACKAGE);
        symlink(
            install_path.join("Contents/MacOS/terminalle"),
            &binary_install_path,
        )?;
        println!("{}", binary_install_path.display());
    } else {
        println!("{}", app.display());
    }
    Ok(())
}

fn terminalle_version(root: &PathBuf) -> Result<String> {
    let metadata = MetadataCommand::new().current_dir(root).no_deps().exec()?;
    let package = metadata
        .packages
        .iter()
        .find(|package| package.name == TERMINALLE_PACKAGE)
        .unwrap();
    Ok(package.version.to_string())
}

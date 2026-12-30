use std::path::PathBuf;

use clap::{Parser, Subcommand};

pub const DEFAULT_CONFIG: &str = "testing/h5lens-probe/h5lens.toml";
pub const DEFAULT_WORK_DIR: &str = "/tmp/h5lens";

#[derive(Debug, Parser)]
#[command(
    name = "h5p-lens",
    about = "Bounded HDFGroup/h5lens corpus runner and static libhdf5 differential oracle"
)]
pub struct Cli {
    #[arg(long, global = true, env = "H5LENS_DIR", default_value = DEFAULT_WORK_DIR)]
    pub work_dir: PathBuf,

    #[arg(long, global = true, default_value = DEFAULT_CONFIG)]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Clone or update the pinned upstream HDFGroup/h5lens checkout.
    Fetch {
        #[arg(long)]
        clean: bool,
    },

    /// Generate the h5policy test corpus using pinned Python tool versions.
    Corpus {
        /// Directory containing `h5cc` and `h5repack` (prepended to PATH).
        #[arg(long)]
        hdf5_bindir: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },

    /// Run the bounded corpus sweep and libhdf5 differential check.
    Sweep {
        #[arg(long)]
        probe: PathBuf,
        /// Optional `h5cc`/`h5repack` directory used if corpus generation is needed.
        #[arg(long)]
        hdf5_bindir: Option<PathBuf>,
        #[arg(long)]
        no_diff: bool,
        /// Skip automatic `fetch` and `corpus` materialization (assumes work-dir is ready).
        #[arg(long)]
        skip_setup: bool,
    },

    /// Compare probe output against the static libhdf5 oracle on one file.
    Compare {
        #[arg(long)]
        probe: PathBuf,
        file: PathBuf,
    },

    /// Show matching upstream expectation, case, and libhdf5-evidence records.
    Info { query: String },

    #[command(name = "_native-manifest", hide = true)]
    NativeManifest { file: PathBuf },
}

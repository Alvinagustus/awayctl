use std::path::PathBuf;

use awayctl_sys::RegionPriority;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::audit::DEFAULT_WARN_LAYERS;
use crate::config::DEFAULT_WORKER_CONFIG_PATH;
use crate::metadata::DEFAULT_HELD_JSON_PATH;
use crate::pins::DEFAULT_PINS_PATH;

#[derive(Debug, Parser)]
#[command(
    name = "awayctl",
    version,
    about = "Live /dev/virtax-control ABI v2 put_away control plane for Virtax hosts"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show node-wide HELD summary, worker.toml put_away config, and memory PSI
    Status(StatusArgs),
    /// Show per-VM / per-region RAM (held), swap (away), and CoW attribution
    Top(TopArgs),
    /// Show deduplicated per-layer HOLDS(8) runs, refcounts, and CoW classification
    Layers(LayersArgs),
    /// Audit orphan regions, active swap holders, unmatched regions, and layer depth
    Audit(AuditArgs),
    /// Atomically update live put_away keep ceiling with zero worker drain
    Keep(KeepArgs),
    /// Set or query a region's live eviction priority (requires patched virtax_host.ko)
    Priority(PriorityArgs),
    /// Keep a VM's memory in RAM, whatever else is put away (requires patched virtax_host.ko)
    Pin(PinArgs),
    /// Give a VM its normal priority back, and forget its saved pin
    Unpin(UnpinArgs),
    /// List the saved pins and how each VM stands now
    Pins(PinsArgs),
    /// Pin every saved VM again, once or for as long as it runs
    Repin(RepinArgs),
    /// Keep VMs' memory in RAM on a stock virtax_host.ko by reading it through over and over
    Guard(GuardArgs),
    /// Closed-loop PSI + swap-room hysteresis controller for adaptive keep tuning
    Watch(WatchArgs),
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    #[arg(long, default_value = DEFAULT_WORKER_CONFIG_PATH)]
    pub worker_config: PathBuf,

    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum TopSort {
    #[default]
    Total,
    Held,
    Away,
    Unique,
}

#[derive(Debug, Args)]
pub struct TopArgs {
    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long, value_enum, default_value_t = TopSort::Total)]
    pub sort: TopSort,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct LayersArgs {
    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub shared_only: bool,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct AuditArgs {
    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub drain_check: bool,

    #[arg(long, default_value_t = DEFAULT_WARN_LAYERS)]
    pub warn_layers: usize,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct KeepArgs {
    /// New keep memory ceiling (e.g., 256MiB, 4GiB, or raw integer bytes)
    #[arg(required_unless_present = "disable")]
    pub size: Option<String>,

    #[arg(long, default_value = DEFAULT_WORKER_CONFIG_PATH)]
    pub worker_config: PathBuf,

    #[arg(long)]
    pub backing_file: Option<String>,

    /// Explicitly pass an empty backing file path to disable put_away
    #[arg(long, conflicts_with_all = ["size", "backing_file", "allow_zero"])]
    pub disable: bool,

    /// Allow a keep below 8 KiB, 0 included, which the module itself refuses from virtax 0.1.28 on.
    /// Running machines may stall under it: for a host with none
    #[arg(long)]
    pub allow_zero: bool,

    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityArg {
    Bulk,
    Normal,
    High,
    Pinned,
    Query,
}

impl PriorityArg {
    /// The tier to set, or none to query.
    pub fn tier(self) -> Option<RegionPriority> {
        match self {
            Self::Bulk => Some(RegionPriority::Bulk),
            Self::Normal => Some(RegionPriority::Normal),
            Self::High => Some(RegionPriority::High),
            Self::Pinned => Some(RegionPriority::Pinned),
            Self::Query => None,
        }
    }
}

#[derive(Debug, Args)]
pub struct PriorityArgs {
    /// Kernel region name (e.g., region-1) or Virtax machine ID (mch_*)
    pub region: String,

    /// Target eviction tier (bulk, normal, high, pinned) or query. A VM with a saved pin is
    /// pinned again by `repin`: take the pin back with `unpin`
    #[arg(value_enum)]
    pub tier: PriorityArg,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PinArgs {
    /// Kernel region name (e.g., region-1) or Virtax machine ID (mch_*)
    pub region: String,

    /// Save the pin for `awayctl repin`: a VM that hibernates or stops comes back without it
    #[arg(long)]
    pub save: bool,

    /// Pin even if the pinned VMs could then take more than 90% of keep
    #[arg(long)]
    pub over_limit: bool,

    #[arg(long, default_value = DEFAULT_PINS_PATH)]
    pub pins_file: PathBuf,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UnpinArgs {
    /// Kernel region name (e.g., region-1) or Virtax machine ID (mch_*)
    pub region: String,

    #[arg(long, default_value = DEFAULT_PINS_PATH)]
    pub pins_file: PathBuf,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PinsArgs {
    #[arg(long, default_value = DEFAULT_PINS_PATH)]
    pub pins_file: PathBuf,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RepinArgs {
    /// Go on until stopped, and report each change
    #[arg(long)]
    pub watch: bool,

    /// Time between two looks with --watch
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(50..=60_000))]
    pub interval_ms: u64,

    #[arg(long, default_value = DEFAULT_PINS_PATH)]
    pub pins_file: PathBuf,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    /// One JSON list a line
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GuardArgs {
    /// Virtax machine IDs (mch_*) or kernel region names (e.g., region-1)
    #[arg(required = true)]
    pub targets: Vec<String>,

    /// Time from the start of one pass over the memory to the start of the next
    #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u64).range(1..=60_000))]
    pub interval_ms: u64,

    /// The keep in force, when it was changed by hand on a stock module (default: AWAY_STATS(18), or worker.toml's)
    #[arg(long)]
    pub keep: Option<String>,

    /// Seconds between two reports
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(..=86_400))]
    pub report: u64,

    #[arg(long, default_value = DEFAULT_WORKER_CONFIG_PATH)]
    pub worker_config: PathBuf,

    #[arg(long, default_value = DEFAULT_HELD_JSON_PATH)]
    pub held_json: PathBuf,

    /// One JSON object a line: a pass each report, then the summary
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PsiMetric {
    #[default]
    Full,
    Some,
}

#[derive(Debug, Args)]
pub struct WatchArgs {
    #[arg(long)]
    pub min_keep: String,

    #[arg(long)]
    pub max_keep: String,

    /// Starting keep ceiling (defaults to live kernel keep via AWAY_STATS(18) or worker.toml fallback, clamped to [min-keep, max-keep])
    #[arg(long)]
    pub initial_keep: Option<String>,

    #[arg(long, default_value = "128MiB")]
    pub step: String,

    #[arg(long, default_value_t = 10.0)]
    pub psi_high: f64,

    #[arg(long, default_value_t = 1.0)]
    pub psi_low: f64,

    /// PSI metric to evaluate against --psi-high and --psi-low (default: full)
    #[arg(long, value_enum, default_value_t = PsiMetric::Full)]
    pub psi_metric: PsiMetric,

    /// Relax keep upward when kernel pages_brought_in/s reaches this threshold (requires patched virtax_host.ko)
    #[arg(long)]
    pub thrash_high: Option<f64>,

    #[arg(long, default_value = "256MiB")]
    pub min_room: String,

    /// Cooldown seconds between keep updates
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(..=86_400))]
    pub cooldown: u64,

    /// Poll interval in seconds
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..=86_400))]
    pub interval: u64,

    #[arg(long, default_value = DEFAULT_WORKER_CONFIG_PATH)]
    pub worker_config: PathBuf,

    #[arg(long)]
    pub backing_file: Option<String>,

    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// Put the keep found at startup back when watch exits: the live kernel value, no limit included (AWAY_STATS(18)), or worker.toml's on a stock module
    #[arg(long)]
    pub restore_on_exit: bool,

    #[arg(long)]
    pub dry_run: bool,

    #[arg(long)]
    pub json: bool,
}

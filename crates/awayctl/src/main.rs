use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use awayctl::attribution::{build_attribution, sort_regions};
use awayctl::audit::run_audit;
use awayctl::bytes::parse_bytes;
use awayctl::cli::{
    AuditArgs, Cli, Command, GuardArgs, KeepArgs, LayersArgs, PinArgs, PinsArgs, PriorityArgs,
    RepinArgs, StatusArgs, TopArgs, UnpinArgs, WatchArgs,
};
use awayctl::config::load_worker_config;
use awayctl::guard::{guard_until_stopped, GuardConfig};
use awayctl::metadata::{load_held_json, load_held_json_or_empty, HeldMetadata, HeldReader};
use awayctl::output::{
    print_audit_human, print_guard_pass_human, print_guard_summary_human, print_json,
    print_json_line, print_keep_human, print_layers_human, print_priority_human,
    print_saved_pins_human, print_status_human, print_top_human, StatusOutput,
};
use awayctl::pins::{self, PinOptions, PinState, PinStore, SavedPin};
use awayctl::psi::{read_memory_psi, DEFAULT_PSI_MEMORY_PATH};
use awayctl::stop::running_until_signalled;
use awayctl::watch::{resolve_initial_keep, resolve_restore_keep, run_watch, WatchConfig};
use awayctl::{
    execute_keep, execute_priority, explain, locate, resolve_backing_file, resolve_live_keep,
    resolve_priority_target, KeepSource,
};
use awayctl_sys::{DeviceControl, DeviceMemory, RegionPriority, VirtaxControl};
use clap::Parser;
use serde::Serialize;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {}", explain(&err));
            ExitCode::from(1)
        }
    }
}

/// held.json, and a warning on stderr when it cannot be read.
fn read_held(path: &Path) -> (HeldMetadata, Vec<String>) {
    let (meta, warning) = load_held_json_or_empty(path);
    if let Some(w) = &warning {
        eprintln!("warning: {w}");
    }
    (meta, Vec::from_iter(warning))
}

/// Keeps what came of something a command can do without, or its warning.
fn or_warn<T, E: std::fmt::Display>(answer: Result<T, E>, warnings: &mut Vec<String>) -> Option<T> {
    answer
        .inspect_err(|err| {
            eprintln!("warning: {err}");
            warnings.push(err.to_string());
        })
        .ok()
}

fn show<T: Serialize>(json_mode: bool, value: &T, print_human: impl Fn(&T)) -> Result<ExitCode> {
    if json_mode {
        print_json(value)?;
    } else {
        print_human(value);
    }
    Ok(ExitCode::SUCCESS)
}

/// As `show`, for a command that prints as it goes.
fn show_line<T: Serialize>(json_mode: bool, value: &T, print_human: impl Fn(&T)) -> Result<()> {
    if json_mode {
        print_json_line(value)?;
    } else {
        print_human(value);
    }
    Ok(())
}

fn resolve_region(target: &str, meta: &HeldMetadata, json_mode: bool) -> Result<String> {
    let (region, from_machine) = resolve_priority_target(target, meta)?;
    if let Some(mch) = from_machine.filter(|_| !json_mode) {
        eprintln!("resolved machine '{mch}' -> region '{region}'");
    }
    Ok(region)
}

fn run_status_command(args: StatusArgs) -> Result<ExitCode> {
    let control = DeviceControl::open_default()?;
    let held = control.held()?;
    let mut warnings = Vec::new();
    let worker_put_away = or_warn(load_worker_config(&args.worker_config), &mut warnings).flatten();
    let psi = or_warn(
        read_memory_psi(Path::new(DEFAULT_PSI_MEMORY_PATH)),
        &mut warnings,
    );
    let worker_keep = worker_put_away.as_ref().and_then(|c| c.keep_bytes);
    let (_, keep_source, away_stats) = resolve_live_keep(&control, worker_keep)?;
    let status = StatusOutput {
        abi_version: control.abi_version(),
        held,
        keep_source,
        away_stats,
        worker_put_away,
        psi,
        warnings,
    };
    show(args.json, &status, print_status_human)
}

fn run_top_command(args: TopArgs) -> Result<ExitCode> {
    let control = DeviceControl::open_default()?;
    let (meta, warnings) = read_held(&args.held_json);
    let mut report = build_attribution(&control, &meta, warnings)?;
    sort_regions(&mut report.regions, args.sort);
    show(args.json, &report, print_top_human)
}

fn run_layers_command(args: LayersArgs) -> Result<ExitCode> {
    let control = DeviceControl::open_default()?;
    let (meta, warnings) = read_held(&args.held_json);
    let mut report = build_attribution(&control, &meta, warnings)?;
    if args.shared_only {
        report.layers.retain(|l| l.is_shared);
    }
    show(args.json, &report, |report| {
        print_layers_human(report, args.shared_only)
    })
}

fn run_audit_command(args: AuditArgs) -> Result<ExitCode> {
    let control = DeviceControl::open_default()?;
    let (meta, warnings) = read_held(&args.held_json);
    let report = run_audit(&control, &meta, args.warn_layers, warnings)?;
    let shown = show(args.json, &report, print_audit_human)?;
    if args.drain_check && !report.drain_ready {
        return Ok(ExitCode::from(2));
    }
    Ok(shown)
}

fn run_keep_command(args: KeepArgs) -> Result<ExitCode> {
    let requested_keep = match &args.size {
        Some(size) => Some(parse_bytes(size)?),
        None => None,
    };
    let (backing_file, worker_cfg, warnings) = resolve_backing_file(
        &args.worker_config,
        args.backing_file.as_deref(),
        args.disable,
    )?;
    for w in warnings {
        eprintln!("{w}");
    }
    let cfg_keep = worker_cfg.as_ref().and_then(|c| c.keep_bytes);
    let backing_size = worker_cfg.as_ref().and_then(|c| c.size_bytes);
    let control = DeviceControl::open_default()?;
    let (previous_keep, previous_keep_source, _) = resolve_live_keep(&control, cfg_keep)?;
    let result = execute_keep(
        &control,
        &backing_file,
        requested_keep,
        previous_keep,
        previous_keep_source,
        backing_size,
        args.disable,
        args.allow_zero,
    )?;
    show(args.json, &result, print_keep_human)
}

fn run_priority_command(args: PriorityArgs) -> Result<ExitCode> {
    let (meta, _) = read_held(&args.held_json);
    let region = resolve_region(&args.region, &meta, args.json)?;
    let control = DeviceControl::open_default()?;
    let result = match args.tier.tier() {
        Some(RegionPriority::Pinned) => pins::pin(&control, &meta, &region, PinOptions::default())?,
        tier => execute_priority(&control, &region, tier)?,
    };
    show(args.json, &result, print_priority_human)
}

fn run_pin_command(args: PinArgs) -> Result<ExitCode> {
    let (meta, _) = read_held(&args.held_json);
    let region = resolve_region(&args.region, &meta, args.json)?;
    let machine = meta.lookup_region(&region).map(|(machine, _)| machine);
    if args.save && machine.is_none() {
        bail!("region '{region}' belongs to no machine in held.json, so its pin cannot be saved");
    }
    let options = PinOptions {
        over_limit: args.over_limit,
    };
    let control = DeviceControl::open_default()?;
    if args.save && !args.over_limit {
        // Also when it is pinned already: `repin` would refuse it later.
        pins::within_limit(&control, &meta, &region)?;
    }
    let result = pins::pin(&control, &meta, &region, options)?;
    if let Some(machine) = machine.filter(|_| args.save) {
        PinStore::new(&args.pins_file)
            .add(machine, options)
            .with_context(|| format!("'{machine}' is pinned, but its pin is not saved"))?;
        eprintln!(
            "saved the pin of '{machine}' in {}",
            args.pins_file.display()
        );
    }
    show(args.json, &result, print_priority_human)
}

fn run_unpin_command(args: UnpinArgs) -> Result<ExitCode> {
    // Without it a VM that is here could not be told from one that is not.
    let meta = load_held_json(&args.held_json)?;
    let machine = meta
        .lookup_region(&args.region)
        .map_or(args.region.as_str(), |(machine, _)| machine);
    // Forgotten first, or a running `repin` would pin the VM again.
    let forgot = PinStore::new(&args.pins_file).remove(machine);
    if let Ok(true) = forgot {
        eprintln!("forgot the saved pin of '{machine}'");
        if locate(machine, &meta)?.is_none() {
            let gone = SavedPin {
                machine_id: machine.to_string(),
                state: PinState::NotHere,
            };
            return show(args.json, &gone, |_| {});
        }
    }
    let region = resolve_region(&args.region, &meta, args.json)?;
    let control = DeviceControl::open_default()?;
    let result = execute_priority(&control, &region, Some(RegionPriority::Normal))?;
    forgot.with_context(|| {
        format!("'{machine}' is unpinned, but a saved pin of it is not forgotten")
    })?;
    show(args.json, &result, print_priority_human)
}

fn open_control() -> Result<Box<dyn VirtaxControl>> {
    Ok(Box::new(DeviceControl::open_default()?))
}

fn run_pins_command(args: PinsArgs) -> Result<ExitCode> {
    let saved = PinStore::new(&args.pins_file).load()?;
    let meta = load_held_json(&args.held_json)?;
    let pins = pins::saved_pins(&mut open_control, &meta, &saved);
    show(args.json, &pins, print_saved_pins_human)
}

fn run_repin_command(args: RepinArgs) -> Result<ExitCode> {
    let store = PinStore::new(&args.pins_file);
    if args.watch {
        let running = running_until_signalled()?;
        let mut held = HeldReader::new(&args.held_json);
        pins::repin_until_stopped(
            &mut open_control,
            &mut || Ok(held.read()?),
            &store,
            Duration::from_millis(args.interval_ms),
            &running,
            &mut |pass| match pass {
                Ok(pins) => show_line(args.json, pins, print_saved_pins_human),
                Err(err) => {
                    eprintln!("error: {err}");
                    Ok(())
                }
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let meta = load_held_json(&args.held_json)?;
    let pins = pins::repin(&mut open_control, &meta, &store)?;
    show_line(args.json, &pins, print_saved_pins_human)?;
    let failed = |pin: &SavedPin| matches!(pin.state, PinState::Failed { .. });
    Ok(ExitCode::from(u8::from(pins.iter().any(failed))))
}

fn run_guard_command(args: GuardArgs) -> Result<ExitCode> {
    let control = DeviceControl::open_default()?;
    let keep_bytes = match args.keep.as_deref().map(parse_bytes).transpose()? {
        Some(keep) => Some(keep),
        None => {
            let worker_keep = match load_worker_config(&args.worker_config) {
                Ok(cfg) => cfg.and_then(|c| c.keep_bytes),
                Err(err) => {
                    eprintln!("warning: {err}");
                    None
                }
            };
            let (keep, source, _) = resolve_live_keep(&control, worker_keep)?;
            match source {
                KeepSource::Kernel => eprintln!(
                    "note: this module has REGION_PRIORITY(17); `awayctl pin` holds the memory without the cost of reading it"
                ),
                KeepSource::Config => {}
                KeepSource::None => eprintln!(
                    "warning: the keep in force is unknown; pass --keep so that guard can refuse memory that does not fit"
                ),
            }
            keep
        }
    };
    let mut held = HeldReader::new(&args.held_json);
    let running = running_until_signalled()?;

    let summary = guard_until_stopped(
        &control,
        &DeviceMemory,
        &mut || Ok(held.read()?),
        &args.targets,
        GuardConfig {
            interval: Duration::from_millis(args.interval_ms),
            keep_bytes,
            report_every: Duration::from_secs(args.report),
        },
        &running,
        &mut |pass| show_line(args.json, pass, print_guard_pass_human),
    )?;
    show_line(args.json, &summary, print_guard_summary_human)?;
    Ok(ExitCode::SUCCESS)
}

fn run_watch_command(args: WatchArgs) -> Result<ExitCode> {
    let min_keep_bytes = parse_bytes(&args.min_keep)?;
    let max_keep_bytes = parse_bytes(&args.max_keep)?;
    let step_bytes = parse_bytes(&args.step)?;
    let min_room_bytes = parse_bytes(&args.min_room)?;

    let cfg = WatchConfig {
        min_keep_bytes,
        max_keep_bytes,
        step_bytes,
        psi_high: args.psi_high,
        psi_low: args.psi_low,
        psi_metric: args.psi_metric,
        thrash_high: args.thrash_high,
        min_room_bytes,
        cooldown: Duration::from_secs(args.cooldown),
        interval: Duration::from_secs(args.interval),
        dry_run: args.dry_run,
    };
    cfg.validate()?;

    let (backing_file, worker_cfg, warnings) =
        resolve_backing_file(&args.worker_config, args.backing_file.as_deref(), false)?;
    for w in warnings {
        eprintln!("{w}");
    }
    let explicit_initial = args.initial_keep.as_deref().map(parse_bytes).transpose()?;
    let worker_keep = worker_cfg.and_then(|c| c.keep_bytes);
    let control = DeviceControl::open_default()?;
    let (active_keep, keep_source, _) = resolve_live_keep(&control, worker_keep)?;
    let initial_keep = resolve_initial_keep(
        explicit_initial,
        active_keep,
        min_keep_bytes,
        max_keep_bytes,
    );
    let sync_initial_keep = explicit_initial.is_some() || active_keep != Some(initial_keep);
    let restore_keep = args
        .restore_on_exit
        .then(|| resolve_restore_keep(active_keep, keep_source, initial_keep));
    if restore_keep.is_some() && keep_source == KeepSource::None {
        eprintln!(
            "warning: the keep in force is unknown (no AWAY_STATS(18), none in worker.toml); --restore-on-exit will set {initial_keep} B"
        );
    }

    run_watch(
        &control,
        &backing_file,
        initial_keep,
        sync_initial_keep,
        restore_keep,
        Path::new(DEFAULT_PSI_MEMORY_PATH),
        args.log_file.as_deref(),
        args.json,
        cfg,
    )?;
    Ok(ExitCode::SUCCESS)
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Status(args) => run_status_command(args),
        Command::Top(args) => run_top_command(args),
        Command::Layers(args) => run_layers_command(args),
        Command::Audit(args) => run_audit_command(args),
        Command::Keep(args) => run_keep_command(args),
        Command::Priority(args) => run_priority_command(args),
        Command::Pin(args) => run_pin_command(args),
        Command::Unpin(args) => run_unpin_command(args),
        Command::Pins(args) => run_pins_command(args),
        Command::Repin(args) => run_repin_command(args),
        Command::Guard(args) => run_guard_command(args),
        Command::Watch(args) => run_watch_command(args),
    }
}

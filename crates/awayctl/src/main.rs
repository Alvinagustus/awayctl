use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use awayctl::attribution::{build_attribution, sort_regions};
use awayctl::audit::run_audit;
use awayctl::bytes::parse_bytes;
use awayctl::cli::{
    Cli, Command, GuardArgs, PinArgs, PinsArgs, PriorityArg, PriorityArgs, RepinArgs, UnpinArgs,
};
use awayctl::config::load_worker_config;
use awayctl::guard::{guard_until_stopped, GuardConfig};
use awayctl::metadata::{load_held_json_or_empty, HeldMetadata};
use awayctl::output::{
    print_audit_human, print_guard_pass_human, print_guard_summary_human, print_json,
    print_json_line, print_keep_human, print_layers_human, print_priority_human,
    print_saved_pins_human, print_status_human, print_top_human, PriorityOutput, StatusOutput,
};
use awayctl::pins::{self, PinState, PinStore, SavedPin};
use awayctl::psi::{read_memory_psi, DEFAULT_PSI_MEMORY_PATH};
use awayctl::stop::running_until_signalled;
use awayctl::watch::{resolve_initial_keep, resolve_restore_keep, run_watch, WatchConfig};
use awayctl::{
    execute_keep, execute_priority, resolve_backing_file, resolve_live_keep,
    resolve_priority_target, KeepSource,
};
use awayctl_sys::{DeviceControl, DeviceMemory, VirtaxControl};
use clap::Parser;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}

/// held.json, with a warning on stderr when it cannot be read.
fn held_or_warn(held_json: &Path) -> HeldMetadata {
    let (meta, warning) = load_held_json_or_empty(held_json);
    if let Some(w) = warning {
        eprintln!("warning: {w}");
    }
    meta
}

fn resolve_region(target: &str, meta: &HeldMetadata, json_mode: bool) -> Result<String> {
    let (region, from_machine) = resolve_priority_target(target, meta)?;
    if let Some(mch) = from_machine.filter(|_| !json_mode) {
        eprintln!("resolved machine '{mch}' -> region '{region}'");
    }
    Ok(region)
}

fn show_priority(result: &PriorityOutput, json_mode: bool) -> Result<ExitCode> {
    if json_mode {
        print_json(result)?;
    } else {
        print_priority_human(result);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_priority_command(args: PriorityArgs) -> Result<ExitCode> {
    let region = resolve_region(&args.region, &held_or_warn(&args.held_json), args.json)?;
    let control = DeviceControl::open_default()?;
    let result = match args.tier {
        PriorityArg::Pinned => pins::pin(&control, &region, false)?,
        tier => execute_priority(&control, &region, tier)?,
    };
    show_priority(&result, args.json)
}

fn run_pin_command(args: PinArgs) -> Result<ExitCode> {
    let meta = held_or_warn(&args.held_json);
    let region = resolve_region(&args.region, &meta, args.json)?;
    let machine = args
        .save
        .then(|| {
            let (machine, _) = meta.lookup_region(&region).with_context(|| {
                format!("region '{region}' belongs to no machine in held.json, so its pin cannot be saved")
            })?;
            Ok::<_, anyhow::Error>(machine)
        })
        .transpose()?;
    let result = pins::pin(&DeviceControl::open_default()?, &region, args.over_limit)?;
    if let Some(machine) = machine {
        PinStore::new(&args.pins_file).add(machine)?;
        eprintln!(
            "saved the pin of '{machine}' in {}",
            args.pins_file.display()
        );
    }
    show_priority(&result, args.json)
}

fn run_unpin_command(args: UnpinArgs) -> Result<ExitCode> {
    let meta = held_or_warn(&args.held_json);
    let machine = meta
        .lookup_region(&args.region)
        .map_or(args.region.as_str(), |(machine, _)| machine);
    // Forgotten first, or a running `repin` could pin the VM again in between.
    let forgotten = PinStore::new(&args.pins_file).remove(machine)?;
    if forgotten {
        eprintln!("forgot the saved pin of '{machine}'");
        if !meta.machines.contains_key(machine) {
            return Ok(ExitCode::SUCCESS);
        }
    }
    let region = resolve_region(&args.region, &meta, args.json)?;
    let control = DeviceControl::open_default()?;
    show_priority(
        &execute_priority(&control, &region, PriorityArg::Normal)?,
        args.json,
    )
}

fn open_control() -> Result<Box<dyn VirtaxControl>> {
    Ok(Box::new(DeviceControl::open_default()?))
}

fn run_pins_command(args: PinsArgs) -> Result<ExitCode> {
    let saved = PinStore::new(&args.pins_file).load()?;
    let pins = pins::saved_pins(&mut open_control, &held_or_warn(&args.held_json), &saved);
    if args.json {
        print_json(&pins)?;
    } else {
        print_saved_pins_human(&pins);
    }
    Ok(ExitCode::SUCCESS)
}

fn run_repin_command(args: RepinArgs) -> Result<ExitCode> {
    let store = PinStore::new(&args.pins_file);
    let show = |pins: &[SavedPin]| {
        if args.json {
            print_json_line(&pins)?;
        } else {
            print_saved_pins_human(pins);
        }
        Ok(())
    };
    if args.watch {
        let running = running_until_signalled()?;
        pins::repin_until_stopped(
            &mut open_control,
            &mut || load_held_json_or_empty(&args.held_json).0,
            &store,
            Duration::from_millis(args.interval_ms),
            &running,
            &mut |pins| show(pins),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let pins = pins::repin(
        &mut open_control,
        &held_or_warn(&args.held_json),
        &store.load()?,
    );
    show(&pins)?;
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
    held_or_warn(&args.held_json);
    let running = running_until_signalled()?;

    let summary = guard_until_stopped(
        &control,
        &DeviceMemory,
        &mut || load_held_json_or_empty(&args.held_json).0,
        &args.targets,
        GuardConfig {
            interval: Duration::from_millis(args.interval_ms),
            keep_bytes,
            report_every: Duration::from_secs(args.report),
        },
        &running,
        &mut |pass| {
            if args.json {
                print_json_line(pass)?;
            } else {
                print_guard_pass_human(pass);
            }
            Ok(())
        },
    )?;
    if args.json {
        print_json_line(&summary)?;
    } else {
        print_guard_summary_human(&summary);
    }
    Ok(ExitCode::SUCCESS)
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Status(args) => {
            let control = DeviceControl::open_default()?;
            let held = control.held()?;
            let mut warnings = Vec::new();
            let worker_put_away = match load_worker_config(&args.worker_config) {
                Ok(cfg) => cfg,
                Err(err) => {
                    warnings.push(err.to_string());
                    eprintln!("warning: {err}");
                    None
                }
            };
            let psi = match read_memory_psi(Path::new(DEFAULT_PSI_MEMORY_PATH)) {
                Ok(p) => Some(p),
                Err(err) => {
                    warnings.push(err.to_string());
                    eprintln!("warning: {err}");
                    None
                }
            };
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
            if args.json {
                print_json(&status)?;
            } else {
                print_status_human(&status);
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Top(args) => {
            let control = DeviceControl::open_default()?;
            let (meta, warning) = load_held_json_or_empty(&args.held_json);
            let mut warnings = Vec::new();
            if let Some(w) = warning {
                eprintln!("warning: {w}");
                warnings.push(w);
            }
            let mut report = build_attribution(&control, &meta, warnings)?;
            sort_regions(&mut report.regions, args.sort);
            if args.json {
                print_json(&report)?;
            } else {
                print_top_human(&report);
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Layers(args) => {
            let control = DeviceControl::open_default()?;
            let (meta, warning) = load_held_json_or_empty(&args.held_json);
            let mut warnings = Vec::new();
            if let Some(w) = warning {
                eprintln!("warning: {w}");
                warnings.push(w);
            }
            let mut report = build_attribution(&control, &meta, warnings)?;
            if args.shared_only {
                report.layers.retain(|l| l.is_shared);
            }
            if args.json {
                print_json(&report)?;
            } else {
                print_layers_human(&report, args.shared_only);
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Audit(args) => {
            let control = DeviceControl::open_default()?;
            let (meta, warning) = load_held_json_or_empty(&args.held_json);
            let mut warnings = Vec::new();
            if let Some(w) = warning {
                eprintln!("warning: {w}");
                warnings.push(w);
            }
            let report = run_audit(&control, &meta, args.warn_layers, warnings)?;
            if args.json {
                print_json(&report)?;
            } else {
                print_audit_human(&report);
            }
            if args.drain_check && !report.drain_ready {
                return Ok(ExitCode::from(2));
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Keep(args) => {
            let requested_keep = if args.disable {
                None
            } else {
                let raw = args.size.as_deref().unwrap_or_default();
                Some(parse_bytes(raw)?)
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
            if args.json {
                print_json(&result)?;
            } else {
                print_keep_human(&result);
            }
            Ok(ExitCode::SUCCESS)
        }

        Command::Priority(args) => run_priority_command(args),

        Command::Pin(args) => run_pin_command(args),

        Command::Unpin(args) => run_unpin_command(args),

        Command::Pins(args) => run_pins_command(args),

        Command::Repin(args) => run_repin_command(args),

        Command::Guard(args) => run_guard_command(args),

        Command::Watch(args) => {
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
    }
}

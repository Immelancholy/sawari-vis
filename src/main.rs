//! Sawari (サワリ) — a high-performance, ultra-customizable terminal audio visualizer.

mod audio;
mod cli;
mod config;
mod dsp;
mod modes;
mod theme;
mod ui;

use anyhow::{Context, Result};
use clap::Parser;

fn main() {
    if let Err(err) = run() {
        eprintln!("sawari: error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = cli::Cli::parse();

    if cli.list_devices {
        return print_devices();
    }

    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(config::default_config_path);
    let (mut cfg, created) = config::load_or_create(&config_path)?;
    if created {
        eprintln!(
            "sawari: generated default config at {}",
            config_path.display()
        );
    }
    cli.apply_overrides(&mut cfg);
    ui::run(cfg, config_path, cli, created)
}

fn print_devices() -> Result<()> {
    let devices =
        audio::list_pulse_devices().context("listing PulseAudio/PipeWire devices")?;
    println!("Audio server: {}", devices.server);
    println!(
        "Default sink:  {}",
        devices.default_sink.as_deref().unwrap_or("(none)")
    );
    println!(
        "Default source: {}",
        devices.default_source.as_deref().unwrap_or("(none)")
    );
    println!();
    println!("Sinks (outputs):");
    if devices.sinks.is_empty() {
        println!("  (none)");
    }
    for sink in &devices.sinks {
        let is_default = devices.default_sink.as_deref() == Some(sink.name.as_str());
        let marker = if is_default { "*" } else { " " };
        let suffix = if is_default { "  (default)" } else { "" };
        println!("  {marker} {}{suffix}", sink.name);
        if !sink.description.is_empty() {
            println!("      {}", sink.description);
        }
        if let Some(monitor) = &sink.monitor {
            println!("      monitor: {monitor}");
        }
    }
    println!();
    println!("Sources (inputs and monitors):");
    if devices.sources.is_empty() {
        println!("  (none)");
    }
    for source in &devices.sources {
        let is_default = devices.default_source.as_deref() == Some(source.name.as_str());
        let marker = if is_default { "*" } else { " " };
        let mut tags: Vec<&str> = Vec::new();
        if is_default {
            tags.push("default");
        }
        if source.is_monitor {
            tags.push("monitor");
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!("  ({})", tags.join(", "))
        };
        println!("  {marker} {}{suffix}", source.name);
        if !source.description.is_empty() {
            println!("      {}", source.description);
        }
    }
    println!();
    println!("Tip: capture a specific source with `sawari --source <name>`.");
    Ok(())
}

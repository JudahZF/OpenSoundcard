use std::{
    env,
    path::{Path, PathBuf},
    process,
};

use opensoundcard_gigace::analysis::{
    analyze_capture_file, format_mac, DecodeProbeReport, DEFAULT_PROBE_CHANNELS,
};

fn main() {
    let args = match Args::parse(env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            print_usage();
            process::exit(2);
        }
    };

    let report = match analyze_capture_file(&args.input, args.max_channels) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("failed to analyze {}: {error}", args.input.display());
            process::exit(1);
        }
    };

    print_report(&args.input, &report);
}

#[derive(Debug)]
struct Args {
    input: PathBuf,
    max_channels: usize,
}

impl Args {
    fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut input = None;
        let mut max_channels = DEFAULT_PROBE_CHANNELS;
        let mut args = args.into_iter();

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    print_usage();
                    process::exit(0);
                }
                "--max-channels" => {
                    let value = args
                        .next()
                        .ok_or_else(|| "--max-channels requires a value".to_string())?;
                    max_channels = value
                        .parse::<usize>()
                        .map_err(|_| "--max-channels must be a positive integer".to_string())?;
                    if max_channels == 0 {
                        return Err("--max-channels must be greater than zero".to_string());
                    }
                }
                _ if arg.starts_with('-') => return Err(format!("unknown option: {arg}")),
                _ => {
                    if input.replace(PathBuf::from(arg)).is_some() {
                        return Err("only one input capture path is supported".to_string());
                    }
                }
            }
        }

        let input = input.ok_or_else(|| "missing input capture path".to_string())?;
        Ok(Self {
            input,
            max_channels,
        })
    }
}

fn print_usage() {
    eprintln!(
        "usage: cargo run -p opensoundcard-gigace --bin gigaace-analyze -- [--max-channels N] <capture.pcap|capture.pcapng|hex.txt>"
    );
}

fn print_report(input: &Path, report: &DecodeProbeReport) {
    println!("input: {}", input.display());
    println!("frame_count: {}", report.frame_count);
    println!("audio_frames: {}", report.audio_frame_count);
    if report.audio_frame_count > 0 {
        println!(
            "live_pcm: offset=24 decode=be-raw peak={:.6}",
            report.audio_peak
        );
    }
    println!("short_gigaace_frames: {}", report.short_gigaace_frame_count);
    println!(
        "invalid_gigaace_frames: {}",
        report.invalid_gigaace_frame_count
    );

    println!("ethertypes:");
    for count in &report.ethertype_counts {
        println!("  0x{:04x}: {}", count.ethertype, count.count);
    }

    println!("mac_pairs:");
    for pair in &report.mac_pairs {
        println!(
            "  {} -> {}: {}",
            format_mac(pair.src_mac),
            format_mac(pair.dst_mac),
            pair.count
        );
    }

    println!("frame_lengths:");
    for length in &report.frame_lengths {
        println!("  {}: {}", length.len, length.count);
    }

    if let Some(best) = report.candidates.first() {
        println!("experimental rankings (do not affect live decoding)");
        println!(
            "best_candidate: offset={} decode={} score={:.3} rms={:.6} peak={:.6} dc={:.6} zero_ratio={:.3} clipping_ratio={:.3} continuity={:.3}",
            best.audio_base_offset,
            best.decode_mode,
            best.score,
            best.rms,
            best.peak,
            best.dc_offset,
            best.zero_ratio,
            best.clipping_ratio,
            best.counter_continuity,
        );
    }

    for alternate in report.candidates.iter().skip(1).take(4) {
        println!(
            "alternate: offset={} decode={} score={:.3} rms={:.6} peak={:.6} dc={:.6} zero_ratio={:.3} clipping_ratio={:.3} continuity={:.3}",
            alternate.audio_base_offset,
            alternate.decode_mode,
            alternate.score,
            alternate.rms,
            alternate.peak,
            alternate.dc_offset,
            alternate.zero_ratio,
            alternate.clipping_ratio,
            alternate.counter_continuity,
        );
    }
}

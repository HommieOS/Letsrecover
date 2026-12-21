use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use undelete::fat32::Fat32;
use undelete::source::Source;

const USAGE: &str = "usage: undelete-fat32 <image> [output-dir]\n\
	Without output-dir the deleted files are only listed.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Quote a value for the csv report.
fn csv(field: &str) -> String {
    format!("\"{}\"", field.replace('"', "\"\""))
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let image = PathBuf::from(args.next().ok_or(USAGE)?);
    let out_dir = args.next().map(PathBuf::from);

    let mut src = Source::open(&image)?;
    let vol = Fat32::open(&mut src)?;
    let found = vol.fin_deleted(&mut src)?;
    eprintln!("{} deleted file(s) found", found.len());

    let mut report = String::from("path,size,modified,state,saved_as\n");
    let (mut saved, mut failed) = (0, 0);
    for f in &found {
        let mut state = f.health.label().to_string();
        let mut saved_as = String::new();
        if let Some(dir) = &out_dir {
            match vol.recover(&mut src, f, dir) {
                Ok(path) => {
                    saved += 1;
                    saved_as = path.display().to_string();
                }
                Err(e) => {
                    failed += 1;
                    state = format!("{state}: {e}");
                }
            }
        }
        println!(
            "{:<14} {:>10} {} {}",
            f.health.label(),
            f.size,
            f.modified,
            f.path
        );
        writeln!(
            report,
            "{},{},{},{},{}",
            csv(&f.path),
            f.size,
            f.modified,
            csv(&state),
            csv(&saved_as)
        )?;
    }

    if let Some(dir) = &out_dir {
        fs::create_dir_all(dir)?;
        let report_path = dir.join("report.csv");
        fs::write(&report_path, report)?;
        eprintln!(
            "{saved} recoverd, {failed} skipped. report: {}",
            report_path.display()
        );
    }
    Ok(())
}

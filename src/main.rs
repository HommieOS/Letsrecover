use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use undelete::carve::{scan, write_hit, Options};
use undelete::source::Source;

const USAGE: &str = "usage: undelete <image> <output-dir> [--align BYTES] [--max-mib N]";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let (image, out_dir) = match (args.next(), args.next()) {
        (Some(a), Some(b)) => (PathBuf::from(a), PathBuf::from(b)),
        _ => return Err(USAGE.into()),
    };

    let mut opts = Options::default();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--align" => opts.align = args.next().ok_or("--align needs a value")?.parse()?,
            "--max-mib" => {
                let mib: usize = args.next().ok_or("--max-mib needs a value")?.parse()?;
                opts.max_file_size = mib << 20;
            }
            other => return Err(format!("unknown option {other}\n{USAGE}").into()),
        }
    }
    if opts.align == 0 {
        return Err("--align must be at least 1".into());
    }

    let mut src = Source::open(&image)?;
    eprintln!(
        "scanning {} ({} bytes), read-only...",
        image.display(),
        src.len()
    );
    let hits = scan(&mut src, &opts)?;

    let mut report = String::from("offset,length,type,file\n");
    for hit in &hits {
        let path = write_hit(&mut src, hit, &out_dir)?;
        let name = path.file_name().unwrap().to_string_lossy();
        writeln!(
            report,
            "{},{},{},{}",
            hit.offset,
            hit.len,
            hit.kind.extension(),
            name
        )?;
        println!("0x{:012x} {:>10} bytes {}", hit.offset, hit.len, name);
    }
    fs::create_dir_all(&out_dir)?;
    fs::write(out_dir.join("report.csv"), report)?;
    eprintln!(
        "{} file(s) recovered into {}",
        hits.len(),
        out_dir.display()
    );
    Ok(())
}

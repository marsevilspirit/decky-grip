use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> ExitCode {
    eprintln!("usage: grip-sidecar /absolute/path/to/positions.json");
    eprintln!(
        "       grip-sidecar guide-import-local /absolute/path/to/positions.json --app-id APP --guide-id GUIDE --expected-publication ID < edited.json"
    );
    ExitCode::from(2)
}

fn import_args(flags: &[OsString]) -> Option<[&str; 3]> {
    if flags.len() != 6 {
        return None;
    }
    let mut values = [None; 3];
    for pair in flags.chunks_exact(2) {
        let slot = match pair[0].to_str()? {
            "--app-id" => &mut values[0],
            "--guide-id" => &mut values[1],
            "--expected-publication" => &mut values[2],
            _ => return None,
        };
        if slot.replace(pair[1].to_str()?).is_some() {
            return None;
        }
    }
    Some([values[0]?, values[1]?, values[2]?])
}

fn main() -> ExitCode {
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) } == libc::SIG_ERR {
        eprintln!("grip-sidecar: could not restore SIGPIPE");
        return ExitCode::FAILURE;
    }

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let result = match arguments.as_slice() {
        [path] if PathBuf::from(path).is_absolute() => {
            grip_sidecar::serve(path.into(), io::stdin().lock(), io::stdout())
        }
        [mode, path, flags @ ..] if mode == "guide-import-local" => {
            let path = PathBuf::from(path);
            let Some([app, guide, expected]) = import_args(flags) else {
                return usage();
            };
            grip_sidecar::import_local_edition(&path, app, guide, expected, io::stdin().lock())
                .and_then(|result| writeln!(io::stdout().lock(), "{result}"))
        }
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("grip-sidecar: {error}");
            ExitCode::FAILURE
        }
    }
}

//! The process itself: the real environment in, one server out.
//!
//! Every decision lives in the library, so this file only reads the environment, calls
//! [`mokmok::run`], and turns a failure into one line on stderr and a non-zero exit.

use std::process::ExitCode;

/// Read the environment, then run until the server stops.
fn start() -> Result<(), Box<dyn std::error::Error>> {
    let config = mokmok::parse(|name| std::env::var(name).ok())?;
    mokmok::run(&config)?;
    Ok(())
}

fn main() -> ExitCode {
    let Err(error) = start() else {
        return ExitCode::SUCCESS;
    };
    eprintln!("mokmok: {error}");
    ExitCode::FAILURE
}

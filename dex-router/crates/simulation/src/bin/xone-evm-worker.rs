//! Optional, separately pinned executable for the same one-request EVM worker protocol.
fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--evm-simulation-worker"))
        || args.next().is_some()
    {
        std::process::exit(2);
    }
    if let Err(error) = xone_simulation::worker::run_stdio() {
        eprintln!("{}", error.0);
        std::process::exit(1);
    }
}

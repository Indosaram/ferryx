//! Binary entry point. All command dispatch lives in the library crate.

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--version" => {
            println!("keyferryx {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        [command] if command == "mcp" => {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("keyferryx mcp runtime failed: {error}");
                    return ExitCode::from(4);
                }
            };
            if let Err(error) = runtime.block_on(keyferryx::mcp::run_stdio()) {
                eprintln!("keyferryx mcp failed: {error}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        [command, rest @ ..] if command == "presence-helper" => {
            let helper_args: Vec<&std::ffi::OsStr> = rest.iter().map(OsString::as_os_str).collect();
            return keyferryx::presence_helper::run(&helper_args);
        }
        _ => {}
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("keyferryx runtime failed: {error}");
            return ExitCode::from(4);
        }
    };
    runtime.block_on(keyferryx::cli::run(&args, &keyferryx::cli::SocketTransport))
}

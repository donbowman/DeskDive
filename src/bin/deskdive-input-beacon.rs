#[cfg(all(target_os = "linux", feature = "wayland"))]
fn main() -> std::process::ExitCode {
    match deskdive::input_beacon::run_daemon_cli(std::env::args().skip(1)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("deskdive-input-beacon: {error}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "wayland")))]
fn main() -> std::process::ExitCode {
    eprintln!("deskdive-input-beacon is only available on Linux with --features wayland");
    std::process::ExitCode::from(2)
}

// Direct the unmodified v1 drivers and KK socket lookup to the same isolated server.
use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
    let socket = std::env::current_exe().unwrap().with_file_name("daemon").join("sock");
    let error = Command::new("/root/.local/bin/watchman")
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg("--no-spawn")
        .arg("--no-local")
        .args(std::env::args_os().skip(1))
        .exec();
    eprintln!("Launching Watchman failed: {error}");
    std::process::exit(1);
}

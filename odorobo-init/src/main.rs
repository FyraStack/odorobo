mod image;
mod init;
mod net;

use std::process::ExitCode;

fn main() -> ExitCode {
    init::run()
}

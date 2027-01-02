#![forbid(unsafe_code)]

//! deb-systemd-helper CLI — drop-in compatible with the reference tool.

use sigmaos_deb_systemd_helper as dsh;
use std::process::ExitCode;

fn main() -> ExitCode {
    let prog = std::env::args()
        .next()
        .unwrap_or_else(|| "deb-systemd-helper".to_string());
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(dsh::run_default(&args, &prog) as u8)
}

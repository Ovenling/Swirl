//! Console-free launcher for showing the wheel or quitting Swirl. Keep the normal console on the command-line binary.
#![windows_subsystem = "windows"]

use std::{
    env, io,
    os::windows::process::CommandExt,
    process::{Command, ExitCode, Stdio},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run() -> io::Result<bool> {
    let mut args = env::args_os().skip(1);
    let action = args.next().unwrap_or_else(|| "show".into());
    if args.next().is_some() || !matches!(action.to_str(), Some("show" | "quit")) {
        return Ok(false);
    }
    let cli = env::current_exe()?.with_file_name("swirl.exe");
    Ok(Command::new(cli)
        .arg(action)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success())
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

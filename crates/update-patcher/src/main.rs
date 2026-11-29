//! Applies a staged Flatline update after the player exits.
//!
//! The player downloads and unpacks an update into a staging directory, then
//! starts this helper and exits. The helper waits until the player process is
//! gone, copies the staged files over the application directory, removes the
//! temporary files and starts the updated player again.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Debug)]
struct Args {
    pid: u32,
    staging: PathBuf,
    archive: PathBuf,
    executable: PathBuf,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("update-patcher: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let base = base_dir()?;
    let staging = resolve(&base, &args.staging);
    let archive = resolve(&base, &args.archive);
    let executable = resolve(&base, &args.executable);

    wait_for_exit(args.pid);

    copy_tree(&staging, &base)?;
    remove_file_if_exists(&archive)?;
    remove_dir_if_exists(&staging)?;

    relaunch(&executable, &base)?;
    Ok(())
}

fn parse_args() -> Result<Args, String> {
    let mut pid = None;
    let mut staging = None;
    let mut archive = None;
    let mut executable = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--pid" | "--staging" | "--archive" | "--executable" => {
                args.next().ok_or_else(|| format!("{arg} needs a value"))?
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("{other} is not a known argument")),
        };
        match arg.as_str() {
            "--pid" => {
                pid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("{value} is not a valid process id"))?,
                );
            }
            "--staging" => staging = Some(PathBuf::from(value)),
            "--archive" => archive = Some(PathBuf::from(value)),
            "--executable" => executable = Some(PathBuf::from(value)),
            _ => unreachable!(),
        }
    }

    Ok(Args {
        pid: pid.ok_or("--pid is missing")?,
        staging: staging.ok_or("--staging is missing")?,
        archive: archive.ok_or("--archive is missing")?,
        executable: executable.ok_or("--executable is missing")?,
    })
}

fn print_help() {
    println!(
        "Flatline update helper

Usage:
  update-patcher --pid <PID> --staging <DIR> --archive <FILE> --executable <FILE>

All paths may be absolute or relative to the helper's directory."
    );
}

fn base_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "the helper has no parent directory".to_string())
}

fn resolve(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { base.join(path) }
}

fn wait_for_exit(pid: u32) {
    while process_alive(pid) {
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let filter = format!("PID eq {pid}");
    let output = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            // "INFO: No tasks..." when not found; CSV line contains pid otherwise.
            !text.contains("No tasks") && text.contains(&format!("\"{pid}\""))
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    // kill(pid, 0) equivalent via /proc or kill -0
    Path::new(&format!("/proc/{pid}")).exists() || {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    if !from.is_dir() {
        return Err(format!("staging directory is missing: {}", from.display()));
    }
    let current_exe = std::env::current_exe().ok();
    for entry in
        std::fs::read_dir(from).map_err(|error| format!("read {}: {error}", from.display()))?
    {
        let entry = entry.map_err(|error| format!("read {}: {error}", from.display()))?;
        let source = entry.path();
        let name = entry.file_name();
        let destination = to.join(&name);
        let file_type =
            entry.file_type().map_err(|error| format!("type {}: {error}", source.display()))?;
        if file_type.is_dir() {
            std::fs::create_dir_all(&destination)
                .map_err(|error| format!("create {}: {error}", destination.display()))?;
            copy_tree(&source, &destination)?;
        } else if file_type.is_file() {
            if current_exe.as_ref().is_some_and(|exe| same_path(exe, &destination)) {
                continue;
            }
            copy_file(&source, &destination)?;
        }
    }
    Ok(())
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    // On Windows a running exe can't be overwritten but can be renamed.
    if to.exists() {
        replace_file(from, to)
    } else {
        std::fs::copy(from, to)
            .map(|_| ())
            .map_err(|error| format!("copy {} -> {}: {error}", from.display(), to.display()))
    }
}

fn replace_file(from: &Path, to: &Path) -> Result<(), String> {
    let backup = backup_path(to);
    let _ = std::fs::remove_file(&backup);
    if let Err(error) = std::fs::rename(to, &backup) {
        // If rename fails, try direct remove then copy (for non-locked files).
        std::fs::remove_file(to).map_err(|remove_error| {
            format!(
                "replace {}: rename failed ({error}), remove failed ({remove_error})",
                to.display()
            )
        })?;
    }
    match std::fs::copy(from, to) {
        Ok(_) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::rename(&backup, to);
            Err(format!("copy {} -> {}: {error}", from.display(), to.display()))
        }
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".old");
    path.with_file_name(name)
}

fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", path.display())),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", path.display())),
    }
}

fn relaunch(executable: &Path, dir: &Path) -> Result<(), String> {
    let mut command = Command::new(executable);
    command.current_dir(dir);
    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("relaunch {}: {error}", executable.display()))
}

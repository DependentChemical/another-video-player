//! GitHub release discovery and portable application updates.
//!
//! # Layer 1 of the isolation ladder
//!
//! This crate owns update discovery and installation. It knows nothing about
//! the player or its interface.

use std::io::Write;
use std::path::{Path, PathBuf};

const RELEASE: &str =
    "https://api.github.com/repos/DependentChemical/another-video-player/releases/latest";
const USER_AGENT: &str = concat!("Flatline/", env!("CARGO_PKG_VERSION"));

/// A release newer than the running application.
#[derive(Debug, Clone)]
pub struct Update {
    /// Version parsed from the release tag.
    pub version: String,
    /// Release notes shown before installation.
    pub notes: String,
    /// Platform package URL selected from the release assets.
    pub download_url: String,
}

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: String,
    assets: Vec<Asset>,
}

#[derive(serde::Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Checks GitHub for a newer release and selects this platform's ZIP asset.
pub fn check(current: &str) -> Result<Option<Update>, Error> {
    app_logging::debug(format!(
        "requesting the latest Flatline release: current={current} url={RELEASE}"
    ));
    let release: Release = ureq::get(RELEASE)
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|error| {
            app_logging::warning(format!("the Flatline release request failed: {error}"));
            Error::Request(error.to_string())
        })?
        .body_mut()
        .read_json()
        .map_err(|error| {
            app_logging::warning(format!("the Flatline release response was invalid: {error}"));
            Error::Request(error.to_string())
        })?;
    let version = release.tag_name.strip_prefix('v').unwrap_or(&release.tag_name);
    app_logging::debug(format!("comparing Flatline versions: current={current} latest={version}"));
    if !newer(version, current) {
        return Ok(None);
    }
    let suffix = if cfg!(windows) { "windows-x64.zip" } else { "linux-x86_64.zip" };
    let asset =
        release.assets.into_iter().find(|asset| asset.name.ends_with(suffix)).ok_or_else(|| {
            app_logging::warning(format!(
                "the Flatline release has no {suffix} package: version={version}"
            ));
            Error::MissingAsset(suffix.to_string())
        })?;
    app_logging::notice(format!(
        "Flatline update detected: current={current} latest={version} asset={} url={}",
        asset.name, asset.browser_download_url
    ));
    Ok(Some(Update {
        version: version.to_string(),
        notes: release.body,
        download_url: asset.browser_download_url,
    }))
}

/// Downloads a package and starts the update helper that replaces the app,
/// then exits this process so the helper can overwrite the files.
///
/// `on_progress` is called with a fraction (0.0 to 1.0) as the download
/// proceeds, or with 1.0 when done.
pub fn install<F>(
    update: &Update,
    directory: &Path,
    executable: &Path,
    mut on_progress: F,
) -> Result<(), Error>
where
    F: FnMut(f64) + Send + 'static,
{
    app_logging::notice(format!(
        "downloading the Flatline update package: version={} url={} directory={}",
        update.version,
        update.download_url,
        directory.display()
    ));
    let response = ureq::get(&update.download_url)
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|error| {
            app_logging::error(format!(
                "the Flatline update download request failed: version={} error={error}",
                update.version
            ));
            Error::Request(error.to_string())
        })?;
    let archive = directory.join(".flatline-update.zip");
    let mut output = std::fs::File::create(&archive).map_err(io_error)?;
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let mut reader = response.into_body().into_reader();
    let mut downloaded: u64 = 0;
    let mut buf = vec![0u8; 65536];
    loop {
        let n = std::io::Read::read(&mut reader, &mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(&mut output, &buf[..n]).map_err(io_error)?;
        downloaded += n as u64;
        if content_length > 0 {
            let frac = downloaded as f64 / content_length as f64;
            on_progress(frac.min(1.0));
        }
    }
    output.flush().map_err(io_error)?;
    on_progress(1.0);
    app_logging::debug(format!(
        "Flatline update package downloaded: version={} bytes={downloaded} archive={}",
        update.version,
        archive.display()
    ));
    let staging = directory.join(".flatline-update-staging");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(io_error)?;
    }
    std::fs::create_dir_all(&staging).map_err(io_error)?;
    let file = std::fs::File::open(&archive).map_err(io_error)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| Error::Archive(error.to_string()))?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|error| Error::Archive(error.to_string()))?;
        let Some(relative) = entry.enclosed_name() else { continue };
        let relative = relative.components().skip(1).collect::<PathBuf>();
        if relative.as_os_str().is_empty() {
            continue;
        }
        let destination = staging.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(destination).map_err(io_error)?;
        } else {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(io_error)?;
            }
            let mut file = std::fs::File::create(destination).map_err(io_error)?;
            std::io::copy(&mut entry, &mut file).map_err(io_error)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["flatline", "tools/yt-dlp", helper_name()] {
            let path = staging.join(name);
            if path.is_file() {
                let mut permissions = std::fs::metadata(&path).map_err(io_error)?.permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(path, permissions).map_err(io_error)?;
            }
        }
    }
    let helper = helper_program(directory);
    if !helper.is_file() {
        return Err(Error::Io(format!("the update helper is missing at {}", helper.display())));
    }
    app_logging::notice(format!(
        "starting the Flatline update helper: version={} helper={} staging={} executable={}",
        update.version,
        helper.display(),
        staging.display(),
        executable.display()
    ));
    launch_helper(&helper, directory, &staging, &archive, executable)?;
    Ok(())
}

fn helper_name() -> &'static str {
    if cfg!(windows) { "update-patcher.exe" } else { "update-patcher" }
}

fn helper_program(directory: &Path) -> PathBuf {
    let beside = directory.join(helper_name());
    if beside.is_file() {
        return beside;
    }
    if let Ok(current) = std::env::current_exe()
        && let Some(parent) = current.parent()
    {
        let candidate = parent.join(helper_name());
        if candidate.is_file() {
            return candidate;
        }
        if let Some(target) = parent.parent() {
            for profile in ["debug", "release"] {
                let candidate = target.join(profile).join(helper_name());
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    beside
}

fn relative_or_absolute(base: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(base).unwrap_or(path).to_path_buf()
}

fn launch_helper(
    helper: &Path,
    directory: &Path,
    staging: &Path,
    archive: &Path,
    executable: &Path,
) -> Result<(), Error> {
    let staging = relative_or_absolute(directory, staging);
    let archive = relative_or_absolute(directory, archive);
    let executable = relative_or_absolute(directory, executable);
    let pid = std::process::id().to_string();
    let mut command = std::process::Command::new(helper);
    command
        .arg("--pid")
        .arg(pid)
        .arg("--staging")
        .arg(&staging)
        .arg("--archive")
        .arg(&archive)
        .arg("--executable")
        .arg(&executable)
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    command.spawn().map_err(io_error)?;
    std::process::exit(0)
}

fn newer(candidate: &str, current: &str) -> bool {
    let parse = |value: &str| {
        value.split('.').map(|part| part.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>()
    };
    parse(candidate) > parse(current)
}
fn io_error(error: std::io::Error) -> Error {
    Error::Io(error.to_string())
}

/// Why an update check or installation failed.
#[derive(Debug)]
pub enum Error {
    /// GitHub could not be reached or its response could not be read.
    Request(String),
    /// The release does not include the package for this platform.
    MissingAsset(String),
    /// The downloaded package could not be unpacked safely.
    Archive(String),
    /// A local file operation or helper launch failed.
    Io(String),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(message) => write!(f, "GitHub release request failed: {message}"),
            Self::MissingAsset(name) => write!(f, "release has no {name} package"),
            Self::Archive(message) => write!(f, "release package is invalid: {message}"),
            Self::Io(message) => write!(f, "update could not be installed: {message}"),
        }
    }
}
impl std::error::Error for Error {}

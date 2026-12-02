//! `beam update`: download and install the newest release from GitHub.
//!
//! This is the only time Beam goes online, and only because the user typed
//! the command: Beam never checks for updates on its own. HTTPS goes
//! through the system's `curl` (built into Windows 10 and 11, macOS and
//! Linux), so Beam carries no TLS code. Every download is checked against
//! the release's `SHA256SUMS.txt` before it's installed, and the new
//! program must start and report the right version, or the old one is put
//! back.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

const RELEASES_API: &str = "https://api.github.com/repos/MikeyA-yo/beam/releases?per_page=30";
pub const RELEASES_PAGE: &str = "https://github.com/MikeyA-yo/beam/releases";
/// Downloads must come from this repository's own releases.
const DOWNLOAD_PREFIX: &str = "https://github.com/MikeyA-yo/beam/releases/download/";
const SUMS: &str = "SHA256SUMS.txt";

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error(
        "Beam needs the `curl` program to download updates, and it isn't on this computer. \
         Download the new version from {RELEASES_PAGE} instead"
    )]
    NoCurl,
    #[error("couldn't download {what}{reason}. Check the internet connection and try again")]
    Download { what: &'static str, reason: String },
    #[error("GitHub's answer didn't make sense ({0}). Try again later, or see {RELEASES_PAGE}")]
    BadAnswer(String),
    #[error(
        "the download doesn't match the release's checksum, so it wasn't installed. \
         Try again later"
    )]
    Checksum,
    #[error("couldn't unpack the download: {0}")]
    Unpack(String),
    #[error(
        "couldn't replace {path}: {source}. If Beam is in a system folder, run the update \
         as an administrator (or with sudo)"
    )]
    Install {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "the new version didn't start properly, so the old one was put back. \
         See {RELEASES_PAGE}"
    )]
    Broken,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// A release version like `0.2.0` or `1.1.0-beta.1`, compared by the
/// semantic-versioning rules (a pre-release comes before the release).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Option<String>,
}

impl Version {
    /// Accepts an optional leading `v`, as in tags. Build metadata (`+…`)
    /// is ignored.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, Some(pre.to_owned())),
            Some(_) => return None,
            None => (s, None),
        };
        let mut parts = core.split('.');
        let mut next = || -> Option<u64> {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let core = [next()?, next()?, next()?];
        if parts.next().is_some() {
            return None;
        }
        Some(Version { core, pre })
    }

    pub fn current() -> Self {
        // Cargo guarantees a valid version here; the fallback is never used.
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
            core: [0, 0, 0],
            pre: None,
        })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_pre(a, b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Dot-separated parts: numbers by value and before words, words by text,
/// and more parts after fewer.
fn compare_pre(a: &str, b: &str) -> Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.core;
        write!(f, "{major}.{minor}.{patch}")?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// The release download that fits this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    /// As in the release's file names, like `windows-x86_64`.
    name: &'static str,
    /// A `.tar.gz` holding the program, rather than the bare program.
    archive: bool,
}

impl Platform {
    pub const fn this() -> Option<Platform> {
        if cfg!(all(windows, target_arch = "x86_64")) {
            Some(Platform {
                name: "windows-x86_64",
                archive: false,
            })
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Platform {
                name: "macos-arm64",
                archive: true,
            })
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Some(Platform {
                name: "macos-x86_64",
                archive: true,
            })
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Platform {
                name: "linux-x86_64",
                archive: true,
            })
        } else {
            None
        }
    }

    /// Matches the release workflow's packaging.
    fn asset_name(self, tag: &str) -> String {
        let ext = if self.archive { ".tar.gz" } else { ".exe" };
        format!("beam-{tag}-{}{ext}", self.name)
    }

    /// The folder inside the archive.
    fn archive_dir(self, tag: &str) -> String {
        format!("beam-{tag}-{}", self.name)
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// A newer release to install.
#[derive(Debug)]
pub struct Choice {
    pub version: Version,
    tag: String,
    pub page: String,
    binary: Asset,
    sums: Asset,
}

#[derive(Debug)]
pub enum Outcome {
    UpToDate,
    Newer(Box<Choice>),
    /// A newer version exists, but not for this computer.
    NoDownload(Version),
}

/// The newest published release above `current`. Drafts are skipped, and
/// so are files that don't come from this repository's own releases.
fn pick(releases: Vec<Release>, current: &Version, platform: Platform) -> Outcome {
    let newer = releases
        .into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| Some((Version::parse(&r.tag_name)?, r)))
        .filter(|(v, _)| v > current)
        .max_by(|(a, _), (b, _)| a.cmp(b));
    let Some((version, release)) = newer else {
        return Outcome::UpToDate;
    };
    let find = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name && a.browser_download_url.starts_with(DOWNLOAD_PREFIX))
            .cloned()
    };
    match (find(&platform.asset_name(&release.tag_name)), find(SUMS)) {
        (Some(binary), Some(sums)) => Outcome::Newer(Box::new(Choice {
            version,
            page: if release.html_url.is_empty() {
                RELEASES_PAGE.to_owned()
            } else {
                release.html_url.clone()
            },
            tag: release.tag_name,
            binary,
            sums,
        })),
        _ => Outcome::NoDownload(version),
    }
}

/// The checksum listed for `name` in a `sha256sum` file.
fn listed_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        // `sha256sum` marks binary mode with a `*` before the name.
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// On Windows, the `curl` that ships with Windows, by full path, so a
/// `curl.exe` sitting next to Beam (in Downloads, say) can't stand in for it.
fn curl() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        let system = PathBuf::from(root).join("System32").join("curl.exe");
        if system.is_file() {
            return system;
        }
    }
    PathBuf::from("curl")
}

/// Downloads `url` to `dest` over HTTPS only. `progress` shows curl's
/// progress bar; otherwise its errors go to the debug log.
fn fetch(url: &str, dest: &Path, what: &'static str, progress: bool) -> Result<(), UpdateError> {
    let mut cmd = Command::new(curl());
    cmd.args([
        "--fail",
        "--location",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--retry",
        "2",
        "--connect-timeout",
        "20",
        "--user-agent",
        concat!("beam/", env!("CARGO_PKG_VERSION")),
        if progress {
            "--progress-bar"
        } else {
            "--silent"
        },
        "--output",
    ])
    .arg(dest)
    .arg(url)
    .stdin(Stdio::null());
    if url.starts_with("https://api.github.com/") {
        cmd.args(["--header", "Accept: application/vnd.github+json"]);
    }
    if !progress {
        cmd.stderr(Stdio::piped());
    }
    let output = cmd.output().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => UpdateError::NoCurl,
        _ => UpdateError::Io(e),
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    tracing::debug!("curl {url} failed ({}): {}", output.status, stderr.trim());
    Err(UpdateError::Download {
        what,
        reason: curl_reason(&stderr),
    })
}

/// curl's own one-line explanation, like "Could not resolve host:
/// api.github.com", in brackets. Empty when there isn't one (with a
/// progress bar, curl has already printed it).
fn curl_reason(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| {
            // "curl: (6) Could not resolve host: x" to the part after the code.
            let l = l.strip_prefix("curl: ").unwrap_or(l);
            let l = match l.split_once(") ") {
                Some((code, rest)) if code.starts_with('(') => rest,
                _ => l,
            };
            format!(" ({l})")
        })
        .unwrap_or_default()
}

/// A folder in the temp directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let n: u64 = rand::random();
        let dir = std::env::temp_dir().join(format!("beam-update-{n:016x}"));
        std::fs::create_dir(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `path` with `suffix` added to its file name: `beam.exe` to `beam.exe.old`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(OsString::from).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

/// Removes what an earlier update left behind. Windows can't delete a
/// running program, so the old version waits for the next start.
pub fn remove_leftovers() {
    if let Ok(exe) = std::env::current_exe() {
        for suffix in [".old", ".new"] {
            let _ = std::fs::remove_file(with_suffix(&exe, suffix));
        }
    }
}

/// Puts `new` in place of `exe`, keeping the old program until `works`
/// confirms the new one starts. On any failure the old one is put back.
fn swap(new: &Path, exe: &Path, works: impl FnOnce(&Path) -> bool) -> Result<(), UpdateError> {
    let install_error = |source| UpdateError::Install {
        path: exe.to_path_buf(),
        source,
    };
    // Staged next to the program, so the final step is a rename on the
    // same drive.
    let staged = with_suffix(exe, ".new");
    let old = with_suffix(exe, ".old");
    std::fs::copy(new, &staged).map_err(install_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::Permissions::from_mode(0o755);
        if let Err(e) = std::fs::set_permissions(&staged, mode) {
            let _ = std::fs::remove_file(&staged);
            return Err(install_error(e));
        }
    }
    let _ = std::fs::remove_file(&old);
    // Windows allows renaming a running program, just not replacing it.
    if let Err(e) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&staged);
        return Err(install_error(e));
    }
    if let Err(e) = std::fs::rename(&staged, exe) {
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&staged);
        return Err(install_error(e));
    }
    if !works(exe) {
        let _ = std::fs::remove_file(exe);
        let _ = std::fs::rename(&old, exe);
        return Err(UpdateError::Broken);
    }
    // Fails on Windows while this process runs; the next start cleans up.
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// True if `exe --version` reports `version`.
fn reports_version(exe: &Path, version: &Version) -> bool {
    let output = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)
            .and_then(Version::parse)
            .is_some_and(|v| &v == version),
        _ => false,
    }
}

/// Unpacks the release archive with the system's `tar` and returns the
/// program inside.
fn unpack(
    archive: &Path,
    into: &Path,
    platform: Platform,
    tag: &str,
) -> Result<PathBuf, UpdateError> {
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| UpdateError::Unpack(format!("couldn't run tar: {e}")))?;
    if !status.success() {
        return Err(UpdateError::Unpack(format!("tar failed ({status})")));
    }
    let program = into.join(platform.archive_dir(tag)).join("beam");
    if program.is_file() {
        Ok(program)
    } else {
        Err(UpdateError::Unpack("the program wasn't in it".to_owned()))
    }
}

/// `beam update`, or `beam update --check` to only look.
pub fn run(check_only: bool) -> Result<(), UpdateError> {
    let current = Version::current();
    let Some(platform) = Platform::this() else {
        println!(
            "There's no ready-made Beam for this kind of computer, so it can't update itself."
        );
        println!("Build the latest version from source instead:");
        println!("  cargo install --git https://github.com/MikeyA-yo/beam");
        return Ok(());
    };

    println!("Checking GitHub for a newer Beam (you have {current})…");
    let scratch = Scratch::new()?;
    let list = scratch.0.join("releases.json");
    fetch(RELEASES_API, &list, "the list of releases", false)?;
    let releases: Vec<Release> = serde_json::from_slice(&std::fs::read(&list)?)
        .map_err(|e| UpdateError::BadAnswer(e.to_string()))?;

    let choice = match pick(releases, &current, platform) {
        Outcome::UpToDate => {
            println!("You have the latest version.");
            return Ok(());
        }
        Outcome::NoDownload(version) => {
            println!("Beam {version} is out, but there's no download for this computer yet.");
            println!("See {RELEASES_PAGE}");
            return Ok(());
        }
        Outcome::Newer(choice) => choice,
    };
    if check_only {
        println!(
            "Beam {} is available. Run `beam update` to install it.",
            choice.version
        );
        println!("What's new: {}", choice.page);
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    // Through any symlink (Homebrew-style installs) to the real file.
    let target = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());

    println!("Downloading Beam {}…", choice.version);
    let download = scratch.0.join(&choice.binary.name);
    fetch(
        &choice.binary.browser_download_url,
        &download,
        "the new version",
        true,
    )?;
    let sums = scratch.0.join(SUMS);
    fetch(
        &choice.sums.browser_download_url,
        &sums,
        "the checksums",
        false,
    )?;
    let listed = listed_sum(&std::fs::read_to_string(&sums)?, &choice.binary.name)
        .ok_or(UpdateError::Checksum)?;
    if sha256_file(&download)? != listed {
        return Err(UpdateError::Checksum);
    }
    println!("Checked the download against the release's checksums.");

    let program = if platform.archive {
        let unpacked = scratch.0.join("unpacked");
        std::fs::create_dir(&unpacked)?;
        unpack(&download, &unpacked, platform, &choice.tag)?
    } else {
        download
    };
    swap(&program, &target, |exe| {
        reports_version(exe, &choice.version)
    })?;

    println!();
    println!(
        "Done: Beam {} is installed at {}",
        choice.version,
        exe.display()
    );
    println!("What's new: {}", choice.page);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn reads_versions() {
        assert_eq!(v("v0.1.0").to_string(), "0.1.0");
        assert_eq!(v("1.2.3-beta.1").to_string(), "1.2.3-beta.1");
        assert_eq!(v("1.2.3+build.5").to_string(), "1.2.3");
        assert_eq!(v(" 10.20.30 ").to_string(), "10.20.30");
        for bad in [
            "", "v", "1", "1.2", "1.2.3.4", "1.2.x", "1..3", "1.2.3-", "a.b.c", "-1.2.3",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?}");
        }
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn orders_versions_like_semver() {
        let ordered = [
            "0.1.0",
            "0.1.1",
            "0.2.0",
            "0.10.0",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "2.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("v1.0.0"), v("1.0.0"));
    }

    const WINDOWS: Platform = Platform {
        name: "windows-x86_64",
        archive: false,
    };
    const LINUX: Platform = Platform {
        name: "linux-x86_64",
        archive: true,
    };

    fn release(tag: &str, draft: bool, files: &[&str]) -> Release {
        Release {
            tag_name: tag.to_owned(),
            draft,
            html_url: format!("{RELEASES_PAGE}/tag/{tag}"),
            assets: files
                .iter()
                .map(|name| Asset {
                    name: (*name).to_owned(),
                    browser_download_url: format!("{DOWNLOAD_PREFIX}{tag}/{name}"),
                })
                .collect(),
        }
    }

    fn full(tag: &str) -> Release {
        release(
            tag,
            false,
            &[
                &format!("beam-{tag}-windows-x86_64.exe"),
                &format!("beam-{tag}-linux-x86_64.tar.gz"),
                SUMS,
            ],
        )
    }

    #[test]
    fn picks_the_newest_published_release() {
        let releases = vec![
            full("v0.1.0"),
            full("v0.3.0"),
            release("v0.9.0", true, &["beam-v0.9.0-windows-x86_64.exe", SUMS]),
            full("v0.2.0"),
            full("nightly"),
        ];
        let Outcome::Newer(choice) = pick(releases, &v("0.1.0"), WINDOWS) else {
            panic!("expected an update");
        };
        assert_eq!(choice.version, v("0.3.0"));
        assert_eq!(choice.binary.name, "beam-v0.3.0-windows-x86_64.exe");
        assert_eq!(choice.sums.name, SUMS);
        assert!(choice.page.ends_with("/tag/v0.3.0"));
    }

    #[test]
    fn nothing_newer_means_up_to_date() {
        assert!(matches!(
            pick(vec![full("v0.1.0"), full("v0.0.9")], &v("0.1.0"), WINDOWS),
            Outcome::UpToDate
        ));
        assert!(matches!(
            pick(Vec::new(), &v("0.1.0"), WINDOWS),
            Outcome::UpToDate
        ));
        // A pre-release of the version we have is older.
        assert!(matches!(
            pick(vec![full("v0.2.0-beta.1")], &v("0.2.0"), WINDOWS),
            Outcome::UpToDate
        ));
    }

    #[test]
    fn a_release_without_this_platform_or_checksums_is_not_installed() {
        let no_linux = release("v0.2.0", false, &["beam-v0.2.0-windows-x86_64.exe", SUMS]);
        assert!(matches!(
            pick(vec![no_linux], &v("0.1.0"), LINUX),
            Outcome::NoDownload(ver) if ver == v("0.2.0")
        ));
        let no_sums = release("v0.2.0", false, &["beam-v0.2.0-windows-x86_64.exe"]);
        assert!(matches!(
            pick(vec![no_sums], &v("0.1.0"), WINDOWS),
            Outcome::NoDownload(_)
        ));
    }

    #[test]
    fn downloads_must_come_from_this_repository() {
        let mut r = full("v0.2.0");
        for asset in &mut r.assets {
            asset.browser_download_url = asset
                .browser_download_url
                .replace("MikeyA-yo/beam", "someone-else/beam");
        }
        assert!(matches!(
            pick(vec![r], &v("0.1.0"), WINDOWS),
            Outcome::NoDownload(_)
        ));
        let mut r = full("v0.2.0");
        for asset in &mut r.assets {
            asset.browser_download_url = asset.browser_download_url.replace("https:", "http:");
        }
        assert!(matches!(
            pick(vec![r], &v("0.1.0"), WINDOWS),
            Outcome::NoDownload(_)
        ));
    }

    #[test]
    fn reads_the_github_release_list() {
        let json = r#"[{"tag_name":"v0.2.0","draft":false,"prerelease":true,
            "html_url":"https://github.com/MikeyA-yo/beam/releases/tag/v0.2.0",
            "assets":[{"name":"beam-v0.2.0-linux-x86_64.tar.gz","size":1,
              "browser_download_url":"https://github.com/MikeyA-yo/beam/releases/download/v0.2.0/beam-v0.2.0-linux-x86_64.tar.gz"},
              {"name":"SHA256SUMS.txt",
              "browser_download_url":"https://github.com/MikeyA-yo/beam/releases/download/v0.2.0/SHA256SUMS.txt"}]}]"#;
        let releases: Vec<Release> = serde_json::from_str(json).unwrap();
        let Outcome::Newer(choice) = pick(releases, &v("0.1.0"), LINUX) else {
            panic!("expected an update");
        };
        assert_eq!(choice.tag, "v0.2.0");
        assert_eq!(LINUX.archive_dir(&choice.tag), "beam-v0.2.0-linux-x86_64");
    }

    #[test]
    fn finds_the_listed_checksum() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!(
            "{a}  beam-v0.2.0-linux-x86_64.tar.gz\n{b} *beam-v0.2.0-windows-x86_64.exe\nshort  x\n"
        );
        assert_eq!(
            listed_sum(&sums, "beam-v0.2.0-linux-x86_64.tar.gz"),
            Some(a)
        );
        assert_eq!(
            listed_sum(&sums, "beam-v0.2.0-windows-x86_64.exe"),
            Some(b.to_lowercase())
        );
        assert_eq!(listed_sum(&sums, "x"), None);
        assert_eq!(listed_sum(&sums, "beam-v0.2.0"), None);
    }

    #[test]
    fn explains_why_a_download_failed() {
        assert_eq!(
            curl_reason("curl: (6) Could not resolve host: api.github.com\n"),
            " (Could not resolve host: api.github.com)"
        );
        assert_eq!(
            curl_reason("curl: (22) The requested URL returned error: 403\n"),
            " (The requested URL returned error: 403)"
        );
        assert_eq!(curl_reason("something odd"), " (something odd)");
        assert_eq!(curl_reason("  \n"), "");
        let e = UpdateError::Download {
            what: "the list of releases",
            reason: curl_reason("curl: (28) Connection timed out"),
        };
        assert_eq!(
            e.to_string(),
            "couldn't download the list of releases (Connection timed out). \
             Check the internet connection and try again"
        );
    }

    #[test]
    fn hashes_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn swaps_in_the_new_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("beam.exe");
        let new = dir.path().join("download");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        swap(&new, &exe, |p| std::fs::read(p).unwrap() == b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!with_suffix(&exe, ".old").exists());
        assert!(!with_suffix(&exe, ".new").exists());
    }

    #[test]
    fn puts_the_old_program_back_if_the_new_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("beam.exe");
        let new = dir.path().join("download");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new, b"broken").unwrap();
        assert!(matches!(
            swap(&new, &exe, |_| false),
            Err(UpdateError::Broken)
        ));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert!(!with_suffix(&exe, ".old").exists());
        assert!(!with_suffix(&exe, ".new").exists());
    }

    #[test]
    fn a_missing_download_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("beam.exe");
        std::fs::write(&exe, b"old").unwrap();
        let err = swap(&dir.path().join("nope"), &exe, |_| true).unwrap_err();
        assert!(matches!(err, UpdateError::Install { .. }));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn the_new_program_is_executable() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("beam");
        let new = dir.path().join("download");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        swap(&new, &exe, |_| true).unwrap();
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn unpacks_a_release_archive() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("beam-v0.2.0-linux-x86_64");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("beam"), b"program").unwrap();
        std::fs::write(src.join("README.md"), b"readme").unwrap();
        let archive = dir.path().join("a.tar.gz");
        let ok = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("beam-v0.2.0-linux-x86_64")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let program = unpack(&archive, &out, LINUX, "v0.2.0").unwrap();
        assert_eq!(std::fs::read(program).unwrap(), b"program");
        // The wrong tag means the program isn't where we look.
        let out2 = dir.path().join("out2");
        std::fs::create_dir(&out2).unwrap();
        assert!(unpack(&archive, &out2, LINUX, "v0.3.0").is_err());
    }
}

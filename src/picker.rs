//! The PC's own folder and file chooser, opened from the PC's Beam page.
//!
//! A web page can't use the browser's picker for this: browsers hide the
//! location of whatever is picked, and Beam needs the location to share it
//! in place. So the page asks Beam, and Beam opens the operating system's
//! chooser on the PC: the Explorer-style dialog on Windows, `osascript` on
//! macOS, and `zenity` or `kdialog` on Linux.
//!
//! Tests swap in [`Fake`], so they never open a window.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thiserror::Error;

#[cfg(windows)]
mod win;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One folder.
    Folder,
    /// Any number of files.
    Files,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum PickError {
    #[error(
        "this PC has no chooser Beam can open (on Linux, install zenity or kdialog), \
         so paste a path instead"
    )]
    Unavailable,
    #[error("a chooser is already open on this PC; finish with that one first")]
    Busy,
    #[error("couldn't open the chooser: {0}")]
    Failed(String),
}

/// Something that can ask the person at the PC to pick. Blocking.
pub trait Backend: Send + Sync + 'static {
    /// The picked paths; empty if they cancelled.
    fn pick(&self, kind: Kind) -> Result<Vec<PathBuf>, PickError>;
}

/// The chooser, with at most one open at a time: a second click while one
/// is open would otherwise stack windows the person has to find.
#[derive(Clone)]
pub struct Picker {
    backend: Arc<dyn Backend>,
    open: Arc<AtomicBool>,
}

impl Picker {
    pub fn system() -> Self {
        Self::with_backend(System)
    }

    pub fn with_backend(backend: impl Backend) -> Self {
        Self {
            backend: Arc::new(backend),
            open: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Waits as long as the person takes to choose.
    pub async fn pick(&self, kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        if self.open.swap(true, Ordering::AcqRel) {
            return Err(PickError::Busy);
        }
        let backend = self.backend.clone();
        let result = tokio::task::spawn_blocking(move || backend.pick(kind)).await;
        self.open.store(false, Ordering::Release);
        result.map_err(|e| PickError::Failed(e.to_string()))?
    }
}

/// For tests: answers with fixed paths, or with an error.
pub struct Fake {
    answer: Result<Vec<PathBuf>, PickError>,
    delay: std::time::Duration,
}

impl Fake {
    pub fn picks(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            answer: Ok(paths.into_iter().collect()),
            delay: std::time::Duration::ZERO,
        }
    }

    pub fn cancels() -> Self {
        Self::picks([])
    }

    pub fn fails(error: PickError) -> Self {
        Self {
            answer: Err(error),
            delay: std::time::Duration::ZERO,
        }
    }

    /// Takes this long to answer, like a person choosing.
    pub fn slowly(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }
}

impl Backend for Fake {
    fn pick(&self, _kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        std::thread::sleep(self.delay);
        self.answer.clone()
    }
}

/// Call when Beam stops: a chooser still open would otherwise leave the
/// browser window it belongs to frozen (Windows only).
pub fn on_exit() {
    #[cfg(windows)]
    win::release_owner();
}

struct System;

impl Backend for System {
    #[cfg(windows)]
    fn pick(&self, kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        win::pick(kind)
    }

    #[cfg(target_os = "macos")]
    fn pick(&self, kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        mac::pick(kind)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn pick(&self, kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        linux::pick(kind)
    }
}

/// Paths a chooser printed, one per line.
#[cfg_attr(windows, allow(dead_code))]
fn lines_to_paths(out: &[u8]) -> Vec<PathBuf> {
    String::from_utf8_lossy(out)
        .lines()
        .map(|l| l.trim_end_matches(['\r', '\n']))
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::{Kind, PickError, lines_to_paths};

    pub fn pick(kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        // `activate` brings the chooser in front of the browser.
        let script: &[&str] = match kind {
            Kind::Folder => &[
                "activate",
                "set f to choose folder with prompt \"Choose a folder to share with your phone\"",
                "POSIX path of f",
            ],
            Kind::Files => &[
                "activate",
                "set fs to choose file with prompt \"Choose files to share with your phone\" \
                 with multiple selections allowed",
                "set out to \"\"",
                "repeat with f in fs",
                "set out to out & POSIX path of f & linefeed",
                "end repeat",
                "out",
            ],
        };
        let mut cmd = Command::new("/usr/bin/osascript");
        for line in script {
            cmd.arg("-e").arg(line);
        }
        let out = cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|e| PickError::Failed(e.to_string()))?;
        if out.status.success() {
            return Ok(lines_to_paths(&out.stdout));
        }
        // -128 is AppleScript's "User canceled."
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("-128") {
            Ok(Vec::new())
        } else {
            Err(PickError::Failed(err.trim().to_owned()))
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod linux {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::{Kind, PickError, lines_to_paths};

    pub fn pick(kind: Kind) -> Result<Vec<PathBuf>, PickError> {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
        let (zenity, kdialog): (Vec<&str>, Vec<&str>) = match kind {
            Kind::Folder => (
                vec![
                    "--file-selection",
                    "--directory",
                    "--title=Choose a folder to share with your phone",
                ],
                vec![
                    "--title",
                    "Choose a folder to share with your phone",
                    "--getexistingdirectory",
                    &home,
                ],
            ),
            Kind::Files => (
                vec![
                    "--file-selection",
                    "--multiple",
                    "--separator=\n",
                    "--title=Choose files to share with your phone",
                ],
                vec![
                    "--title",
                    "Choose files to share with your phone",
                    "--getopenfilename",
                    &home,
                    "--multiple",
                    "--separate-output",
                ],
            ),
        };
        for (program, args) in [("zenity", zenity), ("kdialog", kdialog)] {
            let out = match Command::new(program)
                .args(&args)
                .stdin(Stdio::null())
                .output()
            {
                Ok(out) => out,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(PickError::Failed(e.to_string())),
            };
            return match out.status.code() {
                Some(0) => Ok(lines_to_paths(&out.stdout)),
                // Both use 1 for Cancel or closing the window.
                Some(1) => Ok(Vec::new()),
                _ => Err(PickError::Failed(
                    String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                )),
            };
        }
        Err(PickError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn only_one_chooser_at_a_time() {
        let picker = Picker::with_backend(
            Fake::picks([PathBuf::from("a")]).slowly(Duration::from_millis(300)),
        );
        let first = {
            let picker = picker.clone();
            tokio::spawn(async move { picker.pick(Kind::Files).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(picker.pick(Kind::Files).await, Err(PickError::Busy));
        assert_eq!(first.await.unwrap(), Ok(vec![PathBuf::from("a")]));
        // Free again once it's closed.
        assert_eq!(
            picker.pick(Kind::Folder).await,
            Ok(vec![PathBuf::from("a")])
        );
    }

    #[tokio::test]
    async fn an_error_also_frees_the_chooser() {
        let picker = Picker::with_backend(Fake::fails(PickError::Unavailable));
        assert_eq!(picker.pick(Kind::Folder).await, Err(PickError::Unavailable));
        assert_eq!(picker.pick(Kind::Folder).await, Err(PickError::Unavailable));
    }

    #[test]
    fn reads_one_path_per_line() {
        assert_eq!(
            lines_to_paths(b"/Users/me/My Movies/\n/Volumes/SSD/a b.mp4\r\n\n"),
            [
                PathBuf::from("/Users/me/My Movies/"),
                PathBuf::from("/Volumes/SSD/a b.mp4")
            ]
        );
        assert!(lines_to_paths(b"").is_empty());
    }
}

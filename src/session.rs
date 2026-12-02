//! The session key: the secret in the QR code.
//!
//! Beam remembers it between runs, in the user's app-data folder, so a
//! phone that scanned yesterday is still connected after Beam restarts.
//! The key is saved with its lifetime: a session length (`--session`,
//! 24 hours by default, at most 7 days) or no expiry (`--no-expire`).
//! The lifetime sticks: a later run without either option keeps it, so a
//! shortcut that forgets the option doesn't force a rescan. Once a key
//! outlives its lifetime a new one is made and phones scan again.
//! `--new-key` replaces it straight away.
//!
//! While Beam keeps running, the key it started with keeps working: the
//! lifetime is checked at startup, and phones' cookies last that long
//! from when they scanned.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config;

pub const DEFAULT: Duration = Duration::from_secs(24 * HOUR);
pub const MIN: Duration = Duration::from_secs(MINUTE);
pub const MAX: Duration = Duration::from_secs(7 * DAY);

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// Cookie lifetime for `--no-expire`: browsers cap cookies at 400 days.
const FOREVER_COOKIE: Duration = Duration::from_secs(400 * DAY);

const FILE: &str = "session.json";

/// How long a key stays usable across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    For(Duration),
    /// Until `--new-key`.
    Forever,
}

impl Lifetime {
    /// The `Max-Age` for phones' login cookies.
    pub fn cookie_max_age(self) -> Duration {
        match self {
            Lifetime::For(length) => length,
            Lifetime::Forever => FOREVER_COOKIE,
        }
    }

    fn covers(self, age: u64) -> bool {
        match self {
            Lifetime::For(length) => age < length.as_secs(),
            Lifetime::Forever => true,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LengthError {
    #[error("use a number and a unit, like 30m, 12h or 7d")]
    Format,
    #[error("must be at least 1 minute")]
    TooShort,
    #[error("can be at most 7 days (7d)")]
    TooLong,
}

/// Reads `30m`, `12h`, `7d` or `1w`.
pub fn parse_length(s: &str) -> Result<Duration, LengthError> {
    let s = s.trim().to_ascii_lowercase();
    let unit = s.chars().last().ok_or(LengthError::Format)?;
    let number = &s[..s.len() - unit.len_utf8()];
    let per_unit = match unit {
        'm' => MINUTE,
        'h' => HOUR,
        'd' => DAY,
        'w' => 7 * DAY,
        _ => return Err(LengthError::Format),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LengthError::Format);
    }
    // A number too big for u64 is certainly too long.
    let secs = number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(per_unit))
        .ok_or(LengthError::TooLong)?;
    let length = Duration::from_secs(secs);
    if length < MIN {
        Err(LengthError::TooShort)
    } else if length > MAX {
        Err(LengthError::TooLong)
    } else {
        Ok(length)
    }
}

/// "7 days", "3 days 5 hours", "24 hours", "30 minutes". Days only from
/// two days up, since "24 hours" reads better than "1 day". Rounds up to
/// whole minutes, so time that's nearly gone never reads as "0 minutes".
pub fn describe(d: Duration) -> String {
    const PER_HOUR: u64 = HOUR / MINUTE;
    const PER_DAY: u64 = DAY / MINUTE;
    let minutes = d.as_secs().div_ceil(MINUTE);
    if minutes == 0 {
        return "less than a minute".to_owned();
    }
    let days = if minutes >= 2 * PER_DAY {
        minutes / PER_DAY
    } else {
        0
    };
    let rest = minutes - days * PER_DAY;
    let parts = [
        (days, "day"),
        (rest / PER_HOUR, "hour"),
        (rest % PER_HOUR, "minute"),
    ];
    parts
        .iter()
        .filter(|(n, _)| *n > 0)
        // Two units are plenty for a person reading it.
        .take(2)
        .map(|(n, unit)| format!("{n} {unit}{}", if *n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where the key is kept: the user's own app-data folder, which other
/// accounts on the PC can't read.
pub fn default_path() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let dir = var("LOCALAPPDATA").map(|d| d.join("Beam"));
    #[cfg(target_os = "macos")]
    let dir = var("HOME").map(|h| h.join("Library").join("Application Support").join("Beam"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let dir = var("XDG_STATE_HOME")
        .filter(|d| d.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".local").join("state")))
        .map(|d| d.join("beam"));
    dir.map(|d| d.join(FILE))
}

/// The key for this run. No `Debug`, so it can't end up in a log by accident.
pub struct Key {
    pub token: String,
    pub lifetime: Lifetime,
    /// The same key as last run, so phones that scanned it stay connected.
    pub reused: bool,
    /// Saved for the next run. False if the file couldn't be written.
    pub saved: bool,
    created: u64,
}

impl Key {
    /// How long Beam can be restarted without phones scanning again, or
    /// `None` if the key never expires.
    pub fn left(&self, now: SystemTime) -> Option<Duration> {
        match self.lifetime {
            Lifetime::For(length) => Some(
                (UNIX_EPOCH + Duration::from_secs(self.created) + length)
                    .duration_since(now)
                    .unwrap_or_default(),
            ),
            Lifetime::Forever => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    token: String,
    /// Seconds since the Unix epoch.
    created: u64,
    /// Session length in seconds. Missing means the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    length: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_expire: bool,
}

impl Saved {
    fn lifetime(&self) -> Lifetime {
        if self.no_expire {
            Lifetime::Forever
        } else {
            Lifetime::For(self.length.map_or(DEFAULT, Duration::from_secs))
        }
    }

    fn new(token: String, created: u64, lifetime: Lifetime) -> Self {
        let (length, no_expire) = match lifetime {
            Lifetime::For(length) => (Some(length.as_secs()), false),
            Lifetime::Forever => (None, true),
        };
        Saved {
            token,
            created,
            length,
            no_expire,
        }
    }
}

/// The key for this run. `wanted` is the lifetime asked for on the
/// command line, `None` to keep the saved key's own.
///
/// The saved key is reused while it's within both its own lifetime and the
/// wanted one, so a shorter session takes effect at once, and a longer one
/// or `--no-expire` can't bring back a key that already expired. Never
/// fails: a problem with the file just means phones scan again.
pub fn load_or_create(
    path: Option<&Path>,
    wanted: Option<Lifetime>,
    fresh: bool,
    now: SystemTime,
) -> Key {
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();

    if !fresh
        && let Some(path) = path
        && let Some(saved) = read(path)
        && let Some(age) = now_secs.checked_sub(saved.created)
        && saved.lifetime().covers(age)
    {
        let lifetime = wanted.unwrap_or(saved.lifetime());
        if lifetime.covers(age) {
            // Remember a changed lifetime for later runs. If that fails,
            // the next run just uses the old one.
            let saved_ok = lifetime == saved.lifetime()
                || save(
                    path,
                    Saved::new(saved.token.clone(), saved.created, lifetime),
                );
            return Key {
                token: saved.token,
                lifetime,
                reused: true,
                saved: saved_ok,
                created: saved.created,
            };
        }
    }

    let token = config::generate_token();
    let lifetime = wanted.unwrap_or(Lifetime::For(DEFAULT));
    let saved = path.is_some_and(|path| save(path, Saved::new(token.clone(), now_secs, lifetime)));
    Key {
        token,
        lifetime,
        reused: false,
        saved,
        created: now_secs,
    }
}

fn save(path: &Path, saved: Saved) -> bool {
    match write(path, &saved) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                "Couldn't remember this connection, so phones will need to scan again                  after Beam restarts."
            );
            tracing::debug!("could not save the session key to {}: {e}", path.display());
            false
        }
    }
}

fn read(path: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(path).ok()?;
    let saved: Saved = serde_json::from_str(&text).ok()?;
    // The token goes into URLs and a cookie header, so only take one
    // that looks exactly like ours.
    config::looks_like_token(&saved.token).then_some(saved)
}

/// Writes a temporary file and renames it over the old one, so a crash
/// mid-write can't leave half a key behind.
fn write(path: &Path, saved: &Saved) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string(saved)?;
    let tmp = path.with_extension("json.tmp");
    write_private(&tmp, json.as_bytes())?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Only this user may read it. On Windows the app-data folder already
/// takes care of that.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::Lifetime::{For, Forever};
    use super::*;

    const T0: u64 = 1_800_000_000;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn hours(n: u64) -> Duration {
        Duration::from_secs(n * HOUR)
    }

    #[test]
    fn reads_lengths() {
        assert_eq!(parse_length("30m"), Ok(Duration::from_secs(30 * MINUTE)));
        assert_eq!(parse_length("12h"), Ok(hours(12)));
        assert_eq!(parse_length(" 7D "), Ok(MAX));
        assert_eq!(parse_length("1w"), Ok(MAX));
        assert_eq!(parse_length("1m"), Ok(MIN));
        assert_eq!(parse_length("24h"), Ok(DEFAULT));
    }

    #[test]
    fn refuses_bad_lengths() {
        for bad in [
            "", "h", "12", "12x", "1.5h", "-1h", "+1h", "1 h", "1hh", "é",
        ] {
            assert_eq!(parse_length(bad), Err(LengthError::Format), "{bad:?}");
        }
        assert_eq!(parse_length("0m"), Err(LengthError::TooShort));
        assert_eq!(parse_length("8d"), Err(LengthError::TooLong));
        assert_eq!(parse_length("2w"), Err(LengthError::TooLong));
        assert_eq!(parse_length("169h"), Err(LengthError::TooLong));
        assert_eq!(
            parse_length("99999999999999999999d"),
            Err(LengthError::TooLong)
        );
    }

    #[test]
    fn describes_lengths() {
        assert_eq!(describe(MAX), "7 days");
        assert_eq!(describe(DEFAULT), "24 hours");
        assert_eq!(describe(hours(36)), "36 hours");
        assert_eq!(describe(hours(3 * 24 + 5)), "3 days 5 hours");
        assert_eq!(describe(hours(48)), "2 days");
        assert_eq!(
            describe(Duration::from_secs(90 * MINUTE)),
            "1 hour 30 minutes"
        );
        assert_eq!(describe(Duration::from_secs(30 * MINUTE)), "30 minutes");
        assert_eq!(describe(Duration::from_secs(1)), "1 minute");
        assert_eq!(describe(Duration::ZERO), "less than a minute");
        assert_eq!(
            describe(Duration::from_secs(DAY + MINUTE)),
            "24 hours 1 minute"
        );
        // Two units at most: the minutes are dropped.
        assert_eq!(
            describe(Duration::from_secs(2 * DAY + HOUR + MINUTE)),
            "2 days 1 hour"
        );
    }

    #[test]
    fn remembers_the_key_until_it_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Beam").join(FILE);

        let first = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0));
        assert!(!first.reused);
        assert!(first.saved);
        assert!(path.is_file());

        let later = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0 + 23 * HOUR));
        assert!(later.reused);
        assert_eq!(later.token, first.token);
        assert_eq!(later.left(at(T0 + 23 * HOUR)), Some(hours(1)));

        let expired = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0 + 24 * HOUR));
        assert!(!expired.reused);
        assert_ne!(expired.token, first.token);
    }

    #[test]
    fn a_shorter_session_takes_effect_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let first = load_or_create(Some(&path), Some(For(MAX)), false, at(T0));
        let short = load_or_create(Some(&path), Some(For(hours(1))), false, at(T0 + 2 * HOUR));
        assert!(!short.reused);
        assert_ne!(short.token, first.token);
    }

    #[test]
    fn the_lifetime_sticks_until_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let first = load_or_create(Some(&path), Some(For(MAX)), false, at(T0));
        // A run without --session keeps the 7 days.
        let plain = load_or_create(Some(&path), None, false, at(T0 + 3 * DAY));
        assert!(plain.reused);
        assert_eq!(plain.lifetime, For(MAX));
        assert_eq!(plain.token, first.token);
        // Until it runs out.
        let late = load_or_create(Some(&path), None, false, at(T0 + 7 * DAY));
        assert!(!late.reused);
        assert_eq!(late.lifetime, For(DEFAULT));
    }

    #[test]
    fn no_expire_keeps_the_key_until_a_new_one_is_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let first = load_or_create(Some(&path), Some(Forever), false, at(T0));
        assert_eq!(first.lifetime, Forever);
        assert_eq!(first.left(at(T0)), None);
        assert_eq!(first.lifetime.cookie_max_age(), FOREVER_COOKIE);

        // A year later, without the option: still the same key.
        let later = load_or_create(Some(&path), None, false, at(T0 + 365 * DAY));
        assert!(later.reused);
        assert_eq!(later.lifetime, Forever);
        assert_eq!(later.token, first.token);

        // --session turns expiry back on, and this key is far too old.
        let session = load_or_create(Some(&path), Some(For(MAX)), false, at(T0 + 365 * DAY));
        assert!(!session.reused);
        assert_ne!(session.token, first.token);
        let next = load_or_create(Some(&path), None, false, at(T0 + 365 * DAY + 1));
        assert_eq!(next.lifetime, For(MAX));
        assert_eq!(next.token, session.token);
    }

    #[test]
    fn no_expire_adopts_a_live_key_but_never_revives_an_expired_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let first = load_or_create(Some(&path), Some(For(hours(1))), false, at(T0));
        let adopted = load_or_create(Some(&path), Some(Forever), false, at(T0 + 30 * MINUTE));
        assert!(adopted.reused);
        assert_eq!(adopted.token, first.token);
        assert_eq!(adopted.lifetime, Forever);
        // The change was saved.
        let later = load_or_create(Some(&path), None, false, at(T0 + 30 * DAY));
        assert_eq!(later.token, first.token);

        // A key from a short session that already ran out stays dead.
        let short = load_or_create(Some(&path), Some(For(hours(1))), true, at(T0));
        let revived = load_or_create(Some(&path), Some(Forever), false, at(T0 + 2 * HOUR));
        assert!(!revived.reused);
        assert_ne!(revived.token, short.token);
    }

    #[test]
    fn a_key_saved_before_lifetimes_counts_as_24_hours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let token = config::generate_token();
        std::fs::write(&path, format!(r#"{{"token":"{token}","created":{T0}}}"#)).unwrap();
        let key = load_or_create(Some(&path), None, false, at(T0 + 23 * HOUR));
        assert!(key.reused);
        assert_eq!(key.lifetime, For(DEFAULT));
        let key = load_or_create(Some(&path), None, false, at(T0 + 25 * HOUR));
        assert!(!key.reused);
    }

    #[test]
    fn new_key_replaces_the_saved_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let first = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0));
        let fresh = load_or_create(Some(&path), Some(For(DEFAULT)), true, at(T0 + 1));
        assert!(!fresh.reused);
        assert_ne!(fresh.token, first.token);
        // And the old one is gone for good.
        let next = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0 + 2));
        assert_eq!(next.token, fresh.token);
    }

    #[test]
    fn a_bad_file_means_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let good = config::generate_token();
        for contents in [
            "not json".to_owned(),
            format!(r#"{{"token":"{good}"}}"#),
            format!(r#"{{"token":"ABC; Path=/","created":{T0}}}"#),
            format!(r#"{{"token":"{}","created":{T0}}}"#, good.to_uppercase()),
            // Made in the future: the clock was changed.
            format!(r#"{{"token":"{good}","created":{}}}"#, T0 + HOUR),
        ] {
            std::fs::write(&path, &contents).unwrap();
            let key = load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0));
            assert!(!key.reused, "{contents}");
            assert!(config::looks_like_token(&key.token));
        }
    }

    #[test]
    fn works_without_anywhere_to_save() {
        let key = load_or_create(None, Some(For(DEFAULT)), false, at(T0));
        assert!(!key.reused);
        assert!(!key.saved);

        // A file where the folder should be.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("Beam");
        std::fs::write(&blocker, b"x").unwrap();
        let key = load_or_create(Some(&blocker.join(FILE)), Some(For(DEFAULT)), false, at(T0));
        assert!(!key.saved);
        assert!(config::looks_like_token(&key.token));
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        load_or_create(Some(&path), Some(For(DEFAULT)), false, at(T0));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

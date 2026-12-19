//! Backups as they lie on the gateway's host (issue #501): which files are
//! backups by their name, how many are kept, and the note written beside
//! each. `lanting` writes them and the gateway lists them, so both read
//! them alike here.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Backups kept where `lanting update` writes them, unless `backups_kept`
/// says otherwise.
pub const KEPT: u32 = 5;

/// The most `backups_kept` may be: a larger number is taken for a mistake,
/// as each backup holds every chat and file.
pub const MAX_KEPT: u32 = 100;

/// The format of [`Note`].
pub const NOTE_FORMAT: u32 = 1;

/// `backups_kept` checked: at most [`MAX_KEPT`]; 0 removes none.
pub fn check_kept(kept: u32) -> Result<(), String> {
    if kept > MAX_KEPT {
        return Err(format!(
            "backups_kept = {kept} must be at most {MAX_KEPT}; 0 removes no backup"
        ));
    }
    Ok(())
}

/// The time in the name of a backup as `lanting backup` and `lanting update`
/// name them, `lanting-backup-<time>.tar.gz` or
/// `lanting-backup-before-v<X.Y.Z>-<time>.tar.gz` with `<time>` as
/// `YYYYMMDD-HHMMSS`; `None` for any other name. The times sort as they
/// read.
#[must_use]
pub fn stamp_of(name: &str) -> Option<&str> {
    let rest = name
        .strip_prefix("lanting-backup-")?
        .strip_suffix(".tar.gz")?;
    let (head, stamp) = rest.split_at_checked(rest.len().checked_sub(15)?)?;
    let bytes = stamp.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if !(digits(0..8) && bytes[8] == b'-' && digits(9..15)) {
        return None;
    }
    if !head.is_empty() {
        let tag = head.strip_prefix("before-")?.strip_suffix('-')?;
        let version = tag.strip_prefix('v')?;
        if !version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || crate::release::parse_version(version).is_none()
        {
            return None;
        }
    }
    Some(stamp)
}

/// Where the note of backup `archive` is: beside it, as `<archive>.json`.
#[must_use]
pub fn note_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_os_string();
    name.push(".json");
    PathBuf::from(name)
}

/// What made a backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `lanting update`, before it installed a release.
    BeforeUpdate,
    /// `lanting backup`.
    Manual,
    /// Made by something a later release knows of.
    #[serde(other)]
    Unknown,
}

/// The note beside a backup: what can be said of it without opening the
/// archive, which holds everyone's chats and files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub format: u32,
    /// The `lanting` that made it, whose release can restore it.
    pub lanting_version: String,
    /// RFC 3339.
    pub created_at: String,
    /// How many agents it holds.
    pub agents: usize,
    /// What is not in it, and why.
    #[serde(default)]
    pub incomplete: Vec<String>,
    pub kind: Kind,
    /// The release `lanting update` installed after it, as its tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_release: Option<String>,
}

/// The note `text` holds, as this release reads it: `None` for a note of a
/// format it does not know, or not a note at all, which is as good as none.
#[must_use]
pub fn read_note(text: &str) -> Option<Note> {
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    let Format { format } = serde_json::from_str(text).ok()?;
    if format != NOTE_FORMAT {
        return None;
    }
    serde_json::from_str(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backups_are_known_by_their_name() {
        assert_eq!(
            stamp_of("lanting-backup-20261219-101500.tar.gz"),
            Some("20261219-101500")
        );
        assert_eq!(
            stamp_of("lanting-backup-before-v0.4.2-20261219-101500.tar.gz"),
            Some("20261219-101500")
        );
        for other in [
            "lanting-backup-20261219-101500.tar.gz.json",
            "lanting-backup-20261219-101500.tar.gz.partial",
            "lanting-backup-2026121-101500.tar.gz",
            "lanting-backup-20261219_101500.tar.gz",
            "lanting-backup-20261219-1015000.tar.gz",
            "lanting-backup-before-0.4.2-20261219-101500.tar.gz",
            "lanting-backup-before-v0.4-20261219-101500.tar.gz",
            "lanting-backup-before-v0.4.2-rc1-20261219-101500.tar.gz",
            "lanting-backup-before-v 0.4.2-20261219-101500.tar.gz",
            "lanting-backup-x20261219-101500.tar.gz",
            "lanting-backup-２０２６１２１９-101500.tar.gz",
            "lanting-backup-.tar.gz",
            "other-20261219-101500.tar.gz",
            "",
        ] {
            assert_eq!(stamp_of(other), None, "{other}");
        }
    }

    #[test]
    fn the_note_reads_as_written() {
        assert_eq!(
            note_path(Path::new("/root/lanting-backup-20261219-101500.tar.gz")),
            Path::new("/root/lanting-backup-20261219-101500.tar.gz.json")
        );
        let note = Note {
            format: NOTE_FORMAT,
            lanting_version: "0.4.1".into(),
            created_at: "2026-12-19T10:15:00+00:00".into(),
            agents: 3,
            incomplete: vec![],
            kind: Kind::BeforeUpdate,
            for_release: Some("v0.4.2".into()),
        };
        let json = serde_json::to_value(&note).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "format": 1,
                "lanting_version": "0.4.1",
                "created_at": "2026-12-19T10:15:00+00:00",
                "agents": 3,
                "incomplete": [],
                "kind": "before_update",
                "for_release": "v0.4.2",
            })
        );
        assert_eq!(serde_json::from_value::<Note>(json).unwrap(), note);
        let manual = Note {
            kind: Kind::Manual,
            for_release: None,
            ..note
        };
        let json = serde_json::to_value(&manual).unwrap();
        assert_eq!(json["kind"], "manual");
        assert!(json.get("for_release").is_none());
        assert_eq!(read_note(&json.to_string()), Some(manual));
    }

    #[test]
    fn a_note_this_release_cannot_read_is_as_none() {
        let note = |format: u32, kind: &str| {
            serde_json::json!({
                "format": format,
                "lanting_version": "0.5.0",
                "created_at": "2027-01-01T00:00:00+00:00",
                "agents": 1,
                "kind": kind,
            })
            .to_string()
        };
        let read = read_note(&note(1, "after_restore")).expect("a kind it does not know");
        assert_eq!(read.kind, Kind::Unknown);
        assert!(read.incomplete.is_empty());
        assert_eq!(read_note(&note(2, "manual")), None);
        assert_eq!(read_note("{\"format\": 1}"), None);
        assert_eq!(read_note("not json"), None);
        assert_eq!(read_note(""), None);
    }

    #[test]
    fn at_most_a_hundred_are_kept() {
        assert!(check_kept(0).is_ok());
        assert!(check_kept(KEPT).is_ok());
        assert!(check_kept(MAX_KEPT).is_ok());
        assert!(check_kept(MAX_KEPT + 1).is_err());
    }
}

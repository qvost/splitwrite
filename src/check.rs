use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub sqlite_integrity: String,
    pub foreign_key_violations: usize,
    pub records: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Issue {
    Integrity {
        message: String,
    },
    ForeignKeys {
        count: usize,
    },
    MissingFile {
        id: String,
        path: String,
    },
    OrphanFile {
        path: String,
    },
    MissingRecord {
        id: String,
    },
    UnexpectedRecord {
        id: String,
    },
    WrongPath {
        id: String,
        actual: String,
        expected: String,
    },
    WrongContent {
        id: String,
        path: String,
        actual: String,
        expected: String,
    },
}

pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let db =
        Connection::open_with_flags(root.join("state.sqlite"), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(250))?;
    let start = Instant::now();
    db.progress_handler(1000, Some(move || start.elapsed() > Duration::from_secs(5)));
    // Leave the journal beside the database. Opening it can perform rollback.
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let sqlite_integrity = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    let foreign_key_violations: usize =
        db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    let mut records = BTreeMap::new();
    let mut query = db.prepare("SELECT id, path FROM records")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id = match row.get_ref(0)? {
            ValueRef::Integer(n) => n.to_string(),
            value => value.as_str()?.to_owned(),
        };
        let path: String = row.get(1)?;
        ensure!(
            !id.is_empty() && id.len() <= 256,
            "expected a nonempty ID of at most 256 bytes"
        );
        ensure!(
            path.len() <= 4096
                && path.split('/').all(|s| !matches!(s, "" | "." | ".."))
                && !path.contains('\0'),
            "invalid relative path for record {id:?}"
        );
        ensure!(records.len() < 1024, "too many records");
        ensure!(
            records.insert(id.clone(), path).is_none(),
            "duplicate record {id:?}"
        );
    }
    let mut files = BTreeMap::new();
    scan(
        &root.join("files"),
        "",
        &mut files,
        &mut (64 << 20),
        &mut 2048,
    )?;
    Ok(Snapshot {
        sqlite_integrity,
        foreign_key_violations,
        records,
        files,
    })
}

fn scan(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
    remaining: &mut u64,
    entries: &mut usize,
) -> Result<()> {
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "expected a directory at {dir:?}"
    );
    ensure!(
        prefix.matches('/').count() <= 32,
        "maximum directory depth exceeded"
    );
    for entry in fs::read_dir(dir)? {
        ensure!(*entries > 0, "over 2048 entries under files/");
        *entries -= 1;
        let entry = entry?;
        let path = format!(
            "{prefix}{}",
            entry.file_name().to_str().context("non-UTF-8 filename")?
        );
        let kind = entry.file_type()?;
        if kind.is_dir() {
            scan(
                &entry.path(),
                &format!("{path}/"),
                files,
                remaining,
                entries,
            )?;
        } else {
            ensure!(kind.is_file(), "expected regular file at {path:?}");
            let mut file = File::open(entry.path())?;
            *remaining = remaining
                .checked_sub(file.metadata()?.len())
                .context("files exceed 64 MiB")?;
            let mut hasher = Sha256::new();
            io::copy(&mut file, &mut hasher)?;
            files.insert(path, format!("{:x}", hasher.finalize()));
        }
    }
    Ok(())
}

impl Snapshot {
    pub fn issues(&self, control: Option<&Self>) -> Vec<Issue> {
        let mut issues = vec![];
        if self.sqlite_integrity != "ok" {
            issues.push(Issue::Integrity {
                message: self.sqlite_integrity.clone(),
            });
        }
        if self.foreign_key_violations != 0 {
            issues.push(Issue::ForeignKeys {
                count: self.foreign_key_violations,
            });
        }
        let mut orphans: BTreeSet<_> = self.files.keys().collect();
        for (id, path) in &self.records {
            orphans.remove(path);
            let content = self.files.get(path);
            if content.is_none() {
                issues.push(Issue::MissingFile {
                    id: id.clone(),
                    path: path.clone(),
                });
            }
            let Some(control) = control else { continue };
            let Some(expected) = control.records.get(id) else {
                issues.push(Issue::UnexpectedRecord { id: id.clone() });
                continue;
            };
            if expected != path {
                issues.push(Issue::WrongPath {
                    id: id.clone(),
                    actual: path.clone(),
                    expected: expected.clone(),
                });
            }
            if let (Some(actual), Some(expected)) = (content, control.files.get(expected))
                && actual != expected
            {
                issues.push(Issue::WrongContent {
                    id: id.clone(),
                    path: path.clone(),
                    actual: actual.clone(),
                    expected: expected.clone(),
                });
            }
        }
        for path in orphans {
            issues.push(Issue::OrphanFile { path: path.clone() });
        }
        if let Some(control) = control {
            for id in control.records.keys() {
                if !self.records.contains_key(id) {
                    issues.push(Issue::MissingRecord { id: id.clone() });
                }
            }
        }
        issues
    }
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integrity { message } => write!(f, "SQLite integrity check failed {message:?}"),
            Self::ForeignKeys { count } => write!(f, "{count} foreign key violations"),
            Self::MissingFile { id, path } => {
                write!(f, "record {id:?} points to missing file {path:?}")
            }
            Self::OrphanFile { path } => write!(f, "orphan file {path:?}"),
            Self::MissingRecord { id } => write!(f, "missing record {id:?}"),
            Self::UnexpectedRecord { id } => write!(f, "unexpected record {id:?}"),
            Self::WrongPath {
                id,
                actual,
                expected,
            } => write!(
                f,
                "record {id:?} points to {actual:?}, expected {expected:?}"
            ),
            Self::WrongContent { id, path, .. } => {
                write!(f, "record {id:?} has different contents at {path:?}")
            }
        }
    }
}

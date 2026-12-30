use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io,
    path::Path,
    time::{Duration, Instant},
};

use crate::{Options, fixture, process::Worker};
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Batch, Connection, OpenFlags,
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    types::ValueRef,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub sqlite_integrity: Option<String>,
    pub foreign_key_violations: Option<usize>,
    pub records: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Issue {
    Unreadable {
        message: String,
    },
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

pub const DEFAULT_QUERY: &str = "SELECT id, path FROM records";

// Inspect only a private copy. SQLite may roll back a hot journal or checkpoint a WAL
// on open or close. Neither operation should run before the application's restart.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Observation {
    Readable(Snapshot),
    Unavailable { inspection_error: String },
}

impl Observation {
    pub fn status(&self) -> String {
        match self {
            Self::Readable(state) => match &state.sqlite_integrity {
                Some(value) => format!("SQLite integrity {value}"),
                None => "worker check completed".into(),
            },
            Self::Unavailable { .. } => "inspection unavailable".into(),
        }
    }

    pub fn compare(&self, control: &Snapshot) -> Vec<Issue> {
        match self {
            Self::Readable(state) => state.issues(Some(control)),
            Self::Unavailable { inspection_error } => vec![Issue::Unreadable {
                message: inspection_error.clone(),
            }],
        }
    }
}

pub fn observe(source: &Path, worker: &Worker, options: &Options) -> Result<Observation> {
    let copy = fixture::copy(source)?;
    let result = match inspect(copy.path(), worker, options) {
        Ok(state) => Observation::Readable(state),
        Err(error) => Observation::Unavailable {
            inspection_error: format!("{error:#}")
                .replace(&copy.path().to_string_lossy().into_owned(), "<fixture>"),
        },
    };
    copy.close()?;
    Ok(result)
}

fn insert_record(records: &mut BTreeMap<String, String>, id: String, path: String) -> Result<()> {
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
    Ok(())
}

fn inspect(root: &Path, worker: &Worker, options: &Options) -> Result<Snapshot> {
    // Hash first, before even a custom check can touch the disposable copy.
    let mut files = BTreeMap::new();
    let base = root.join("files");
    for path in fixture::files(&base)? {
        let mut file = File::open(&path)?;
        let mut hasher = Sha256::new();
        io::copy(&mut file, &mut hasher)?;
        let relative = path
            .strip_prefix(&base)?
            .to_str()
            .context("non-UTF-8 filename")?;
        files.insert(relative.to_owned(), format!("{:x}", hasher.finalize()));
    }
    if options.worker_check {
        let output = root.join("splitwrite-records.json");
        ensure!(
            !output.try_exists()?,
            "splitwrite-records.json is reserved for the check phase"
        );
        worker.start(root, "check", None)?;
        let meta = std::fs::symlink_metadata(&output)
            .context("check must write splitwrite-records.json")?;
        ensure!(
            meta.is_file() && meta.len() <= 8 << 20,
            "invalid check output, expected a regular file up to 8 MiB"
        );
        let rows: Vec<(String, String)> = serde_json::from_reader(File::open(output)?)
            .context("check must return a JSON array of [id, path] string pairs")?;
        let mut records = BTreeMap::new();
        for (id, path) in rows {
            insert_record(&mut records, id, path)?;
        }
        return Ok(Snapshot {
            sqlite_integrity: None,
            foreign_key_violations: None,
            records,
            files,
        });
    }
    let sql = &options.query;
    let db =
        Connection::open_with_flags(root.join("state.sqlite"), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(250))?;
    let start = Instant::now();
    db.progress_handler(1000, Some(move || start.elapsed() > Duration::from_secs(5)));
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 8 << 20)?;
    db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let sqlite_integrity = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    let foreign_key_violations: usize =
        db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    let mut records = BTreeMap::new();
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let mut batch = Batch::new(&db, sql);
    let mut query = batch.next()?.context("provide a SELECT query")?;
    ensure!(
        query.readonly()
            && query.is_explain() == 0
            && query.column_count() == 2
            && batch.next()?.is_none(),
        "expected one SELECT query returning two columns, ID and path"
    );
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id = match row.get_ref(0)? {
            ValueRef::Integer(n) => n.to_string(),
            value => value.as_str()?.to_owned(),
        };
        let path: String = row.get(1)?;
        insert_record(&mut records, id, path)?;
    }
    Ok(Snapshot {
        sqlite_integrity: Some(sqlite_integrity),
        foreign_key_violations: Some(foreign_key_violations),
        records,
        files,
    })
}

impl Snapshot {
    pub fn issues(&self, control: Option<&Self>) -> Vec<Issue> {
        let mut issues = vec![];
        if let Some(message) = &self.sqlite_integrity
            && message != "ok"
        {
            issues.push(Issue::Integrity {
                message: message.clone(),
            });
        }
        if let Some(count) = self.foreign_key_violations
            && count != 0
        {
            issues.push(Issue::ForeignKeys { count });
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
            Self::Unreadable { message } => write!(f, "cannot inspect recovered state {message:?}"),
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

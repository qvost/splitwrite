use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

use anyhow::{Result, bail, ensure};
use rusqlite::Connection;

use crate::Journal;

const SOURCE: &str = "inbox/dawn.ppm";
const DESTINATION: &str = "library/42.ppm";

pub fn arguments(fixed: bool, journal: Journal) -> Vec<OsString> {
    vec![
        "__import".into(),
        if fixed { "fixed" } else { "broken" }.into(),
        match journal {
            Journal::Wal => "wal",
            Journal::Delete => "delete",
        }
        .into(),
    ]
}

fn checkpoint(label: &str) -> Result<()> {
    println!("checkpoint {label}");
    io::stdout().flush()?;
    let mut reply = String::new();
    io::stdin().read_line(&mut reply)?;
    ensure!(reply == "continue\n", "lost contact with splitwrite");
    Ok(())
}

pub fn worker() -> Result<ExitCode> {
    let root = env::current_dir()?;
    ensure!(
        env::var_os("SPLITWRITE_ROOT").as_deref() == Some(root.as_os_str()),
        "expected a splitwrite fixture"
    );
    let mut args = env::args().skip(2);
    let fixed = args.next().as_deref() == Some("fixed");
    let mode = args.next().unwrap();
    let phase = args.next().unwrap();
    let files = Path::new("files");
    if phase == "init" {
        fs::create_dir(files)?;
        fs::create_dir(files.join("inbox"))?;
        fs::create_dir(files.join("library"))?;
        fs::write(
            files.join(SOURCE),
            b"P3\n2 1\n255\n248 176 72 115 152 192\n",
        )?;
        fs::write(files.join("library/7.ppm"), b"P3\n1 1\n255\n21 42 82\n")?;
        let db = Connection::open("state.sqlite")?;
        db.pragma_update(None, "journal_mode", &mode)?;
        db.execute_batch("CREATE TABLE records(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, destination TEXT);
            INSERT INTO records VALUES (7, 'library/7.ppm', NULL);")?;
        db.execute("INSERT INTO records VALUES (42, ?1, NULL)", [SOURCE])?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut db = Connection::open("state.sqlite")?;
    let (path, intent): (String, Option<String>) = db.query_row(
        "SELECT path, destination FROM records WHERE id = 42",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if path == DESTINATION {
        return Ok(ExitCode::SUCCESS);
    }
    ensure!(path == SOURCE, "unknown photo location");
    if fixed && intent.is_none() {
        db.execute(
            "UPDATE records SET destination = ?1 WHERE id = 42",
            [DESTINATION],
        )?;
        checkpoint("intent-recorded")?;
    }
    let source = files.join(SOURCE);
    let destination = files.join(DESTINATION);
    if source.try_exists()? {
        ensure!(!destination.try_exists()?, "destination occupied");
        fs::rename(source, destination)?;
        checkpoint("renamed")?;
    } else if !fixed {
        eprintln!("record 42 still points to {SOURCE}, retry cannot find it");
        return Ok(ExitCode::from(75));
    } else if intent.as_deref() != Some(DESTINATION) || !destination.try_exists()? {
        bail!("cannot resume the recorded move");
    }
    let tx = db.transaction()?;
    tx.execute(
        "UPDATE records SET path = ?1, destination = NULL WHERE id = 42",
        [DESTINATION],
    )?;
    checkpoint("row-updated")?;
    tx.commit()?;
    checkpoint("committed")?;
    Ok(ExitCode::SUCCESS)
}

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub fn directory() -> Result<TempDir> {
    let base = std::env::temp_dir()
        .canonicalize()
        .context("resolve temporary directory")?;
    Ok(tempfile::Builder::new()
        .prefix("splitwrite-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(base)?)
}

pub fn copy(root: &Path) -> Result<TempDir> {
    let tmp = directory()?;
    copy_into(root, tmp.path())?;
    Ok(tmp)
}

pub fn copy_into(root: &Path, dest: &Path) -> Result<()> {
    let mut budget = Budget {
        entries: 2048,
        bytes: 64 << 20,
    };
    visit(root, dest, &mut budget, 0).context("copying fixture")
}

struct Budget {
    entries: usize,
    bytes: u64,
}

fn visit(dir: &Path, dest: &Path, budget: &mut Budget, depth: usize) -> Result<()> {
    ensure!(
        fs::symlink_metadata(dir)?.is_dir(),
        "expected a directory at {dir:?}"
    );
    ensure!(depth <= 32, "maximum directory depth exceeded");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        budget.entries = budget
            .entries
            .checked_sub(1)
            .context("over 2048 fixture entries")?;
        let name = entry.file_name();
        let name = name.to_str().context("non-UTF-8 filename")?;
        let src = entry.path();
        let target = dest.join(name);
        let meta = fs::symlink_metadata(&src)?;
        if meta.is_dir() {
            fs::DirBuilder::new().mode(0o700).create(&target)?;
            visit(&src, &target, budget, depth + 1)?;
        } else {
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "expected a regular file without links at {src:?}"
            );
            budget.bytes = budget
                .bytes
                .checked_sub(meta.len())
                .context("fixture exceeds 64 MiB")?;
            fs::copy(&src, &target)?;
        }
    }
    Ok(())
}

pub fn files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("read {dir:?}"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            } else {
                result.push(entry.path());
            }
        }
    }
    Ok(result)
}

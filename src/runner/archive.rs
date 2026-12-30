use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{Campaign, Case, MAX_REPORT, RecoveryCrash, Report};
use crate::{
    DemoOptions, Options,
    check::{Observation, Snapshot},
    fixture,
    process::{MAX_POINTS, Worker},
};

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u8,
    seed: u64,
    demo: Option<DemoOptions>,
    query: String,
    #[serde(default)]
    worker_check: bool,
    attempts: u8,
    checkpoints: Vec<String>,
    control: Snapshot,
    index: usize,
    after_crash: Observation,
    recovery_crash: Option<RecoveryCrash>,
    input_sha256: BTreeMap<String, String>,
}

pub struct Saved {
    manifest: Manifest,
    input: TempDir,
}

// The directory is a private, validated copy. Include even empty directories
// in the index, since their presence can change an application's recovery.
fn inventory(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("non-UTF-8 filename")?;
            if path.is_dir() {
                result.insert(format!("{name}/"), String::new());
                dirs.push(path);
            } else {
                let mut hash = Sha256::new();
                io::copy(&mut fs::File::open(&path)?, &mut hash)?;
                result.insert(name.into(), format!("{:x}", hash.finalize()));
            }
        }
    }
    Ok(result)
}

impl Campaign<'_> {
    pub(super) fn save(
        &self,
        path: &Path,
        case: &Case,
        input: &Path,
        recovered: &Path,
    ) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let tmp = tempfile::Builder::new()
            .prefix(".splitwrite-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        for (name, source) in [("input", input), ("recovered", recovered)] {
            let dest = tmp.path().join(name);
            fs::create_dir(&dest)?;
            fixture::copy_into(source, &dest)?;
        }
        let manifest = Manifest {
            version: 1,
            seed: self.worker.seed,
            demo: self.worker.demo,
            query: self.options.query.clone(),
            worker_check: self.options.worker_check,
            attempts: self.options.attempts,
            checkpoints: self.report.checkpoints.clone(),
            control: self.report.control.clone(),
            index: case.index,
            after_crash: case.after_crash.clone(),
            recovery_crash: case.recovery_crash.clone(),
            input_sha256: inventory(&tmp.path().join("input"))?,
        };
        fs::write(
            tmp.path().join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        fs::write(
            tmp.path().join("case.json"),
            serde_json::to_vec_pretty(case)?,
        )?;
        renameat_with(CWD, tmp.path(), CWD, path, RenameFlags::NOREPLACE)
            .with_context(|| format!("save failure to a new directory at {path:?}"))?;
        let _ = tmp.keep();
        Ok(())
    }
}

impl Saved {
    pub fn open(
        path: &Path,
        options: &mut Options,
        external: bool,
    ) -> Result<(Self, Option<DemoOptions>)> {
        ensure!(
            fs::symlink_metadata(path)?.is_dir(),
            "expected a saved failure directory"
        );
        let file = path.join("manifest.json");
        let meta = fs::symlink_metadata(&file).context("missing saved manifest")?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_REPORT as u64,
            "invalid saved manifest"
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(file)?).context("invalid saved manifest")?;
        ensure!(manifest.version == 1, "unsupported saved manifest version");
        ensure!(
            (1..=8).contains(&manifest.attempts)
                && (1..=manifest.checkpoints.len()).contains(&manifest.index)
                && manifest.checkpoints.len() <= MAX_POINTS,
            "invalid saved case bounds"
        );
        ensure!(
            manifest.control.issues(None).is_empty(),
            "invalid saved control"
        );
        ensure!(
            external == manifest.demo.is_none(),
            "external fixtures require a worker after -- and built-in demo failures take no worker"
        );
        let input = fixture::copy(&path.join("input"))?;
        ensure!(
            inventory(input.path())? == manifest.input_sha256,
            "saved input has changed"
        );
        options.worker_check = manifest.worker_check;
        options.seed = manifest.seed;
        options.query.clone_from(&manifest.query);
        options.attempts = manifest.attempts;
        let demo = manifest.demo;
        Ok((Self { manifest, input }, demo))
    }

    pub fn replay(self, worker: &Worker, options: &Options) -> Result<Report> {
        let m = self.manifest;
        let mut campaign = Campaign::new(worker, options, m.control, m.checkpoints);
        campaign.report.replayed_from_disk = true;
        let attempts = campaign.restart(self.input.path())?;
        campaign.record(
            self.input.path(),
            None,
            m.index,
            &m.after_crash,
            m.recovery_crash,
            attempts,
        )?;
        self.input.close()?;
        Ok(campaign.report)
    }
}

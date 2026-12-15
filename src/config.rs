//! Editable operator settings. Only the scheduler writes this file.
use crate::pressure::Policy;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use toml_edit::DocumentMut;

#[cfg(test)]
mod tests;

pub(crate) fn path(gate: &Path) -> Result<PathBuf> {
    Ok(gate
        .parent()
        .context("missing Buildslot home")?
        .join("config.toml"))
}

fn document(policy: &Policy) -> Result<DocumentMut> {
    let mut doc = toml_edit::ser::to_document(policy)?;
    for (key, note) in [
        (
            "enabled",
            "false admits all jobs for this user while keeping cancellation available",
        ),
        (
            "max_jobs",
            "Concurrent grants and builds across all projects",
        ),
        ("warning_max_jobs", "Additional cap under memory pressure"),
        (
            "max_memory_percent",
            "Maximum share of total memory reserved by builds",
        ),
        (
            "reserve_mib",
            "Leave at least this much available memory, in MiB",
        ),
        (
            "warning_reserve_mib",
            "Headroom for heavy builds under memory pressure",
        ),
        ("low_memory_mib", "Below this, only light jobs may overlap"),
        ("light_mib", "Estimate and cutoff for light jobs"),
        ("default_mib", "Initial estimate for other builds"),
        (
            "warning_max_mib",
            "Largest job admitted under memory pressure",
        ),
        ("threads", "Maximum suggested threads per build"),
        ("warning_threads", "Thread cap when memory is low"),
        (
            "max_passes",
            "How many light jobs may pass a blocked heavy job",
        ),
        ("cpu_percent", "High aggregate CPU utilization"),
        ("cpu_hot_seconds", "Sustained load before new jobs wait"),
        (
            "cpu_recover_seconds",
            "Time below the CPU threshold before recovery",
        ),
        (
            "disk_low_mib",
            "Queue below this free space on the state volume",
        ),
        (
            "disk_resume_mib",
            "Resume at this many free MiB, above disk_low_mib",
        ),
    ] {
        if let Some(value) = doc.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
            value.decor_mut().set_suffix(format!("  # {note}"));
        }
    }
    Ok(doc)
}

fn parse(text: &str) -> Result<Policy> {
    let doc = text.parse::<DocumentMut>()?;
    ensure!(!doc.is_empty(), "empty configuration");
    let policy: Policy = toml_edit::de::from_document(doc)?;
    policy.validate()?;
    Ok(policy)
}

fn source(path: &Path) -> Result<String> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "configuration must be a regular file"
    );
    let mut text = String::new();
    file.take(65537).read_to_string(&mut text)?;
    ensure!(text.len() <= 65536, "configuration exceeds 64 KiB");
    Ok(text)
}

/// Keep the last accepted text so the normal dispatch loop need not reparse it.
pub(crate) struct Config {
    path: PathBuf,
    accepted: Option<String>,
}

impl Config {
    pub fn open(gate: &Path, previous: &Policy) -> Result<Self> {
        let path = path(gate)?;
        let directory = path.parent().context("missing configuration directory")?;
        fs::create_dir_all(directory)?;
        ensure!(
            directory.canonicalize()? == directory,
            "refusing to follow a symlink to the configuration directory"
        );
        let file = Self {
            path,
            accepted: None,
        };
        // Only seed an absent file. A pre-existing operator edit wins over SQLite.
        if !file.path.try_exists()? {
            let initial = document(previous)?.to_string();
            file.persist(&initial, None)?;
        }
        Ok(file)
    }

    fn persist(&self, text: &str, original: Option<&str>) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(
            self.path
                .parent()
                .context("missing configuration directory")?,
        )?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        if let Some(before) = original {
            ensure!(
                source(&self.path)? == before,
                "configuration changed on disk, inspect the current values before editing"
            );
            tmp.persist(&self.path)?;
        } else if let Err(e) = tmp.persist_noclobber(&self.path)
            && e.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        Ok(())
    }

    pub fn refresh(&mut self) -> Result<Option<Policy>> {
        let text = source(&self.path).with_context(|| self.path.display().to_string())?;
        if self.accepted.as_ref() == Some(&text) {
            return Ok(None);
        }
        let policy = parse(&text).with_context(|| self.path.display().to_string())?;
        self.accepted = Some(text);
        Ok(Some(policy))
    }

    pub fn update(&mut self, patch: &Value) -> Result<Policy> {
        let original = source(&self.path).with_context(|| self.path.display().to_string())?;
        let mut doc = original
            .parse::<DocumentMut>()
            .with_context(|| self.path.display().to_string())?;
        let values = if patch.is_null() {
            toml_edit::ser::to_document(&Policy::default())?
        } else {
            ensure!(patch.is_object(), "expected configuration key/value pairs");
            parse(&original).with_context(|| self.path.display().to_string())?;
            toml_edit::ser::to_document(patch)?
        };
        for (key, mut item) in values.into_table() {
            if let Some(old) = doc.get_mut(&key).and_then(toml_edit::Item::as_value_mut)
                && let Some(new) = item.as_value_mut()
            {
                *new.decor_mut() = std::mem::take(old.decor_mut());
            }
            doc[&key] = item;
        }
        let text = doc.to_string();
        let policy = parse(&text)?;
        if text != original {
            self.persist(&text, Some(&original))?;
        }
        self.accepted = Some(text);
        Ok(policy)
    }
}

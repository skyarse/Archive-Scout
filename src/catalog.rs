use crate::{add_source, disk, snapshots::Store};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

pub fn previous_databases(native_data: &Path, home: &Path) -> Vec<PathBuf> {
    vec![
        native_data.join("where-space/snapshots.sqlite"),
        disk::host_path(
            &home.join(".var/app/io.github.skyarse.WhereSpace/data/where-space/snapshots.sqlite"),
        ),
        disk::host_path(&home.join(".local/share/where-space/snapshots.sqlite")),
    ]
}

fn import_history(old: &Path, target: &Path) -> Result<()> {
    let source = Connection::open_with_flags(old, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.prepare("SELECT id, path, fingerprint FROM sources")?;
    source.prepare("SELECT id, source, scope FROM snapshots")?;
    let temp = tempfile::NamedTempFile::new_in(target.parent().context("Нет папки данных")?)?;
    source
        .execute(
            "VACUUM INTO ?1",
            [temp.path().to_str().context("Путь не в UTF-8")?],
        )
        .context("Не удалось перенести снимки «Куда делось место?»")?;
    // Validate the copy before publishing it. A bad import must not poison later launches.
    {
        let copy = Store::open(temp.path()).map_err(anyhow::Error::from_boxed)?;
        for source in copy.sources().map_err(anyhow::Error::from_boxed)? {
            anyhow::ensure!(source.path.is_absolute(), "Некорректный путь источника");
            copy.snapshots(source.id)
                .map_err(anyhow::Error::from_boxed)?;
        }
    }
    match temp.persist_noclobber(target) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error.into()),
    }
}

pub fn open_snapshots(
    index: &mut Connection,
    target: &Path,
    candidates: &[PathBuf],
) -> Result<Store> {
    let (store, warning) = open_snapshots_with_warning(index, target, candidates)?;
    if let Some(message) = warning {
        eprintln!("{message}");
    }
    Ok(store)
}

pub fn open_snapshots_with_warning(
    index: &mut Connection,
    target: &Path,
    candidates: &[PathBuf],
) -> Result<(Store, Option<String>)> {
    let mut warning = None;
    if !target.try_exists()? {
        for old in candidates.iter().filter(|path| path.is_file()) {
            match import_history(old, target) {
                Ok(()) => break,
                Err(error) => warning = Some(format!("{} — {error:#}", old.display())),
            }
        }
    }
    let store = Store::open(target).map_err(anyhow::Error::from_boxed)?;
    index.execute(
        "ATTACH DATABASE ? AS disk_history",
        [target.to_str().context("Путь не в UTF-8")?],
    )?;
    let transaction = index.transaction()?;
    transaction.execute(
        "CREATE TABLE IF NOT EXISTS catalog_migrations(name TEXT PRIMARY KEY)",
        [],
    )?;
    if transaction.execute(
        "INSERT OR IGNORE INTO catalog_migrations VALUES ('where-space-sources')",
        [],
    )? == 1
    {
        for source in store.sources().map_err(anyhow::Error::from_boxed)? {
            if let Some(path) = source.path.to_str() {
                add_source(&transaction, path)?;
            }
        }
    }
    transaction.commit()?;
    Ok((store, warning))
}

pub fn remove_source(index: &Connection, id: i64) -> Result<()> {
    let transaction = index.unchecked_transaction()?;
    transaction.execute("DELETE FROM disk_history.sources WHERE path=CAST((SELECT path FROM main.sources WHERE id=?1) AS BLOB)", [id])?;
    transaction.execute("DELETE FROM main.sources WHERE id=?", [id])?;
    transaction.commit()?;
    Ok(())
}

/// Register a selection atomically, pinning each mount before the first ZIP scan.
pub fn add_volumes(index: &Connection, volumes: &[disk::Disk]) -> Result<Vec<i64>> {
    let mounts = crate::read_mounts()?;
    let tx = index.unchecked_transaction()?;
    let mut ids = Vec::new();
    for volume in volumes {
        let path = crate::text_path(&volume.path)?;
        let mapped = disk::host_path(&volume.path);
        let mount = crate::mount_for(&mounts, &mapped)
            .filter(|m| m.point == mapped && volume.still_mounted())
            .with_context(|| {
                format!("Точка монтирования изменилась — {path}. Обновите список дисков.")
            })?;
        let id = add_source(&tx, path)?;
        let changed = tx.execute(
            "UPDATE sources SET mount=?1 WHERE id=?2 AND (mount IS NULL OR mount=?1)",
            rusqlite::params![mount.signature, id],
        )?;
        anyhow::ensure!(
            changed == 1,
            "По пути {path} уже сохранён другой накопитель"
        );
        ids.push(id);
    }
    tx.commit()?;
    Ok(ids)
}

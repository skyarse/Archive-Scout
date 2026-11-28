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

pub fn open_snapshots(
    index: &mut Connection,
    target: &Path,
    candidates: &[PathBuf],
) -> Result<Store> {
    if !target.try_exists()? {
        if let Some(old) = candidates.iter().find(|path| path.is_file()) {
            let source = Connection::open_with_flags(old, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            source.prepare("SELECT id, path, fingerprint FROM sources")?;
            source.prepare("SELECT id, source, scope FROM snapshots")?;
            let temp =
                tempfile::NamedTempFile::new_in(target.parent().context("Нет папки данных")?)?;
            source
                .execute(
                    "VACUUM INTO ?1",
                    [temp.path().to_str().context("Путь не в UTF-8")?],
                )
                .context("Не удалось перенести снимки «Куда делось место?»")?;
            match temp.persist_noclobber(target) {
                Ok(_) => {}
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.error.into()),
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
    Ok(store)
}

pub fn remove_source(index: &Connection, id: i64) -> Result<()> {
    let transaction = index.unchecked_transaction()?;
    transaction.execute("DELETE FROM disk_history.sources WHERE path=CAST((SELECT path FROM main.sources WHERE id=?1) AS BLOB)", [id])?;
    transaction.execute("DELETE FROM main.sources WHERE id=?", [id])?;
    transaction.commit()?;
    Ok(())
}

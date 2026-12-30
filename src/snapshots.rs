use crate::{disk as scan, query::NameQuery};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct Source {
    pub id: i64,
    pub path: PathBuf,
    pub fingerprint: String,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: i64,
    pub date: i64,
    pub bytes: i64,
    pub skipped: i64,
    pub issue: Option<String>,
    pub scope: String,
}

#[derive(Debug)]
pub struct Snapshots {
    pub current: Option<Snapshot>,
    pub previous: Option<Snapshot>,
    pub partial: Option<Snapshot>,
    pub previous_partial: Option<Snapshot>,
}

#[derive(Clone, Copy, Debug)]
pub enum Sort {
    Size,
    Change,
    Growth,
    Shrinkage,
}

#[derive(Debug)]
pub struct Row {
    pub path: PathBuf,
    pub directory: bool,
    pub now: Option<i64>,
    pub old: Option<i64>,
    pub certain: bool,
}

impl Row {
    pub fn delta(&self) -> i64 {
        self.now.unwrap_or_default() - self.old.unwrap_or_default()
    }
}

pub const PAGE_SIZE: usize = 100;

pub struct Store {
    db: Connection,
}

fn raw(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn size(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

impl Store {
    pub fn open(file: &Path) -> Result<Self> {
        let db = Connection::open(file)?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -16384;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS sources (
                 id INTEGER PRIMARY KEY,
                 path BLOB NOT NULL UNIQUE,
                 fingerprint TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS snapshots (
                 id INTEGER PRIMARY KEY,
                 source INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                 date INTEGER NOT NULL,
                 bytes INTEGER NOT NULL DEFAULT 0,
                 skipped INTEGER NOT NULL DEFAULT 0,
                 issue TEXT,
                 scope TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS scan_reports (
                 owner INTEGER PRIMARY KEY REFERENCES snapshots(id) ON DELETE CASCADE, body TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS by_source ON snapshots (source, id DESC);
             CREATE TABLE IF NOT EXISTS entries (
                 snapshot INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
                 path BLOB NOT NULL,
                 parent BLOB NOT NULL,
                 directory INTEGER NOT NULL,
                 bytes INTEGER NOT NULL,
                 certain INTEGER NOT NULL,
                 PRIMARY KEY (snapshot, path, directory)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS by_parent ON entries (snapshot, parent, bytes DESC, path);
             CREATE INDEX IF NOT EXISTS by_type ON entries (snapshot, directory, bytes DESC, path);
             CREATE TABLE IF NOT EXISTS gaps (
                 snapshot INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
                 path BLOB NOT NULL,
                 lower BLOB NOT NULL,
                 upper BLOB NOT NULL,
                 PRIMARY KEY (snapshot, path)
             ) WITHOUT ROWID;",
        )?;
        Ok(Self { db })
    }

    pub fn reader(file: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch(
            "PRAGMA cache_size = -16384;
             PRAGMA temp_store = MEMORY;",
        )?;
        Ok(Self { db })
    }

    pub fn cancel_when(
        &mut self,
        stale: impl FnMut() -> bool + Send + 'static,
    ) -> rusqlite::Result<()> {
        self.db.progress_handler(2000, Some(stale))
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        let mut query = self
            .db
            .prepare("SELECT id, path, fingerprint FROM sources ORDER BY path")?;
        let rows = query.query_map([], |row| {
            Ok(Source {
                id: row.get(0)?,
                path: PathBuf::from(OsString::from_vec(row.get(1)?)),
                fingerprint: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_source(&self, path: &Path, data: &Path) -> Result<i64> {
        let path = scan::normalize(path)?;
        let key = scan::root_key(&path)?;
        let data = data
            .parent()
            .ok_or_else(|| io::Error::other("Папка базы не определена."))?;
        let data_path = scan::selected_path(data);
        let (resolved, _) = crate::resolve(&path, crate::filesystem_root().as_deref())?;
        if path.starts_with(&data_path) || resolved.starts_with(&data_path) {
            return Err(
                io::Error::other("Папка данных приложения исключена из сканирования.").into(),
            );
        }
        let fingerprint = key.fingerprint();
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sources WHERE path=? OR fingerprint=?)",
            params![raw(&path), fingerprint],
            |row| row.get(0),
        )?;
        if exists {
            return Err(io::Error::other("Этот источник уже добавлен.").into());
        }
        self.db.execute(
            "INSERT INTO sources(path, fingerprint) VALUES (?, ?)",
            params![raw(&path), fingerprint],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn source(&self, path: &Path) -> Result<Option<Source>> {
        Ok(self
            .db
            .query_row(
                "SELECT id, fingerprint FROM sources WHERE path=?",
                [raw(path)],
                |row| {
                    Ok(Source {
                        id: row.get(0)?,
                        path: path.to_owned(),
                        fingerprint: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn report(&self, snapshot: i64) -> rusqlite::Result<Option<String>> {
        crate::report::read(&self.db, snapshot)
    }

    pub fn scan(
        &mut self,
        source: &Source,
        excluded: Option<(u32, u32, u64)>,
        cancelled: &AtomicBool,
        progress: impl FnMut(&scan::Progress),
    ) -> Result<scan::Report> {
        self.scan_with_rules(
            source,
            excluded,
            &crate::report::Rules::default(),
            cancelled,
            progress,
        )
    }

    pub fn scan_with_rules(
        &mut self,
        source: &Source,
        excluded: Option<(u32, u32, u64)>,
        rules: &crate::report::Rules,
        cancelled: &AtomicBool,
        progress: impl FnMut(&scan::Progress),
    ) -> Result<scan::Report> {
        let tx = self.db.transaction()?;
        let date = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        tx.execute(
            "INSERT INTO snapshots(source, date) VALUES (?, ?)",
            params![source.id, size(date)],
        )?;
        let id = tx.last_insert_rowid();
        let report = {
            let mut put = tx.prepare("INSERT INTO entries(snapshot, path, parent, directory, bytes, certain) VALUES (?, ?, ?, ?, ?, ?)")?;
            let mut gap = tx.prepare(
                "INSERT OR IGNORE INTO gaps(snapshot, path, lower, upper) VALUES (?, ?, ?, ?)",
            )?;
            scan::walk(
                rules,
                &source.path,
                &source.fingerprint,
                excluded,
                cancelled,
                progress,
                |event| match event {
                    scan::Event::Entry(entry) => {
                        let certainty = match (entry.certain, entry.linked) {
                            (false, _) => 0,
                            (true, false) => 1,
                            (true, true) => 2,
                        };
                        let parent = entry.path.parent().unwrap_or(Path::new(""));
                        put.execute(params![
                            id,
                            raw(entry.path),
                            raw(parent),
                            entry.directory,
                            size(entry.bytes),
                            certainty
                        ])
                        .map_err(io::Error::other)?;
                        Ok(())
                    }
                    scan::Event::Gap(path) => {
                        let mut lower = raw(path).to_vec();
                        lower.push(b'/');
                        let mut upper = raw(path).to_vec();
                        upper.push(b'0');
                        gap.execute(params![id, raw(path), lower, upper])
                            .map_err(io::Error::other)?;
                        Ok(())
                    }
                },
            )?
        };
        tx.execute(
            "UPDATE snapshots SET bytes = ?, skipped = ?, issue = ?, scope = ? WHERE id = ?",
            params![
                size(report.bytes),
                size(report.skipped),
                report.first_error,
                report.scope,
                id
            ],
        )?;
        report.stats.save(&tx, id)?;
        if report.skipped == 0 {
            tx.execute(
                "DELETE FROM snapshots WHERE source = ?1 AND
                   (skipped != 0 OR id NOT IN (
                       SELECT id FROM snapshots WHERE source = ?1 AND skipped = 0 ORDER BY id DESC LIMIT 2
                   ))",
                [source.id],
            )?;
        } else {
            tx.execute(
                "DELETE FROM snapshots WHERE source = ?1 AND skipped != 0 AND id NOT IN (
                    SELECT id FROM snapshots WHERE source = ?1 AND skipped != 0 ORDER BY id DESC LIMIT 2
                )", [source.id],
            )?;
        }
        scan::check_cancel(cancelled)?;
        tx.commit()?;
        Ok(report)
    }

    pub fn snapshots(&self, source: i64) -> Result<Snapshots> {
        let mut query = self.db.prepare(
            "SELECT id, date, bytes, skipped, issue, scope FROM snapshots
             WHERE source = ? AND (skipped != 0) = ? ORDER BY id DESC LIMIT 1 OFFSET ?",
        )?;
        let mut snapshot = |partial, offset| {
            query
                .query_row(params![source, partial, offset], |row| {
                    Ok(Snapshot {
                        id: row.get(0)?,
                        date: row.get(1)?,
                        bytes: row.get(2)?,
                        skipped: row.get(3)?,
                        issue: row.get(4)?,
                        scope: row.get(5)?,
                    })
                })
                .optional()
        };
        Ok(Snapshots {
            current: snapshot(false, 0)?,
            previous: snapshot(false, 1)?,
            partial: snapshot(true, 0)?,
            previous_partial: snapshot(true, 1)?,
        })
    }

    pub fn rows(
        &self,
        current: i64,
        previous: Option<i64>,
        folder: Option<&Path>,
        sort: Sort,
        page: usize,
    ) -> Result<Vec<Row>> {
        self.filtered_rows(current, previous, folder, sort, page, "")
    }

    pub fn filtered_rows(
        &self,
        current: i64,
        previous: Option<i64>,
        folder: Option<&Path>,
        sort: Sort,
        page: usize,
        search: &str,
    ) -> Result<Vec<Row>> {
        let filter = if folder.is_some() {
            "e.parent = :parent"
        } else {
            "e.directory = 0 AND :parent IS NULL"
        };
        let filter = if search.trim().is_empty() {
            filter.to_owned()
        } else {
            let query = NameQuery::parse(search)?;
            self.db.create_scalar_function(
                "scout_path_matches",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                move |ctx| {
                    let bytes = ctx.get_raw(0).as_blob()?;
                    Ok(query.matches_path(&String::from_utf8_lossy(bytes)))
                },
            )?;
            format!("{filter} AND scout_path_matches(e.path)")
        };
        let ordering = match (previous, sort) {
            (None, _) => "now DESC",
            (_, Sort::Size) => "coalesce(now, old) DESC",
            (_, Sort::Change) => {
                "CASE WHEN certain THEN abs(coalesce(now, 0) - coalesce(old, 0)) END DESC NULLS LAST"
            }
            (_, Sort::Growth) => {
                "CASE WHEN certain THEN coalesce(now, 0) - coalesce(old, 0) END DESC NULLS LAST"
            }
            (_, Sort::Shrinkage) => {
                "CASE WHEN certain THEN coalesce(now, 0) - coalesce(old, 0) END ASC NULLS LAST"
            }
        };
        let covered = |snapshot| {
            format!(
            "NOT EXISTS (SELECT 1 FROM gaps g WHERE g.snapshot = {snapshot}
                AND (length(g.path) = 0 OR e.path = g.path OR (e.path >= g.lower AND e.path < g.upper)))"
        )
        };
        let certain = |alias, snapshot| {
            format!(
                "({alias}.certain = 1 OR ({alias}.certain = 2 AND NOT EXISTS (SELECT 1 FROM gaps WHERE snapshot = {snapshot})))"
            )
        };
        let certain_now = certain("e", ":now");
        let select = if previous.is_some() {
            let covered_now = covered(":now");
            let covered_old = covered(":old");
            let certain_old = certain("e", ":old");
            let certain_previous_match = certain("p", ":old");
            format!(
                "SELECT e.path, e.directory, e.bytes AS now, p.bytes AS old,
                        CASE WHEN NOT {certain_now} THEN 0
                             WHEN p.snapshot IS NULL THEN {covered_old}
                             ELSE {certain_previous_match} END AS certain
                 FROM entries e LEFT JOIN entries p
                      ON p.snapshot = :old AND p.path = e.path AND p.directory = e.directory
                 WHERE e.snapshot = :now AND {filter}
                 UNION ALL
                 SELECT e.path, e.directory, NULL, e.bytes, {certain_old}
                 FROM entries e
                 WHERE e.snapshot = :old AND {filter}
                   AND NOT EXISTS (SELECT 1 FROM entries n WHERE n.snapshot = :now
                       AND n.path = e.path AND n.directory = e.directory)
                   AND {covered_now}"
            )
        } else {
            format!(
                "SELECT e.path, e.directory, e.bytes AS now, NULL AS old, {certain_now} AS certain FROM entries e
                 WHERE e.snapshot = :now AND {filter} AND :old IS NULL"
            )
        };
        let sql = format!(
            "SELECT * FROM ({select}) ORDER BY {ordering}, path LIMIT :limit OFFSET :offset"
        );
        let mut query = self.db.prepare(&sql)?;
        let rows = query.query_map(
            rusqlite::named_params! {
                ":now": current,
                ":old": previous,
                ":parent": folder.map(raw),
                ":limit": PAGE_SIZE + 1,
                ":offset": page.saturating_mul(PAGE_SIZE),
            },
            |row| {
                Ok(Row {
                    path: PathBuf::from(OsString::from_vec(row.get(0)?)),
                    directory: row.get(1)?,
                    now: row.get(2)?,
                    old: row.get(3)?,
                    certain: row.get(4)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

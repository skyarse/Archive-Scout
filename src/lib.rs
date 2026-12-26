use anyhow::{Context, Result, ensure};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, params};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

pub mod archive;
pub mod catalog;
pub mod disk;
pub mod query;
pub mod report;
pub mod snapshots;

pub use archive::{ArchiveFormat, detect_archive, is_archive};
use query::fold;
pub use query::{SearchKind, SearchScope, search_scoped};

pub const APP_ID: &str = "io.github.skyarse.ArchiveSearch";
pub const HOST_ROOT: &str = "/run/host/root";
pub const PAGE_SIZE: i64 = 250;
pub const NEW: i64 = 0;
pub const ONLINE: i64 = 1;
pub const OFFLINE: i64 = 2;
pub const PARTIAL: i64 = 3;

const VIRTUAL: &[&str] = &[
    "autofs",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fuse.portal",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "proc",
    "pstore",
    "rpc_pipefs",
    "securityfs",
    "sysfs",
    "tracefs",
];

#[derive(Debug)]
pub struct Source {
    pub updated: Option<i64>,
    pub automatic: bool,
    pub id: i64,
    pub path: String,
    pub state: i64,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HitKind {
    #[default]
    ArchiveMember,
    File,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub kind: HitKind,
    pub source_path: String,
    pub archive: PathBuf,
    pub member: String,
    pub ordinal: usize,
    pub stamp: String,
    pub state: i64,
    pub detail: String,
}

impl Hit {
    pub fn is_file(&self) -> bool {
        self.kind == HitKind::File
    }
}

pub fn open_target(path: &Path) -> Result<PathBuf> {
    let (_, physical) = resolve(path, filesystem_root().as_deref())?;
    ensure!(
        fs::metadata(&physical).is_ok_and(|meta| meta.is_file()),
        "Файл не найден на диске. Обновите индекс"
    );
    Ok(physical)
}

pub fn text_path(path: &Path) -> Result<&str> {
    path.to_str().context("Путь не в UTF-8")
}

// Keep existing UTF-8 keys as SQLite TEXT. Only non-UTF-8 paths need a BLOB.
// A display name must never be used as the key or passed to the filesystem.
fn path_key(path: &Path) -> ValueRef<'_> {
    match path.to_str() {
        Some(text) => ValueRef::Text(text.as_bytes()),
        None => ValueRef::Blob(path.as_os_str().as_bytes()),
    }
}

fn path_param(path: &Path) -> ToSqlOutput<'_> {
    ToSqlOutput::Borrowed(path_key(path))
}

fn read_path(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<PathBuf> {
    match row.get_ref(column)? {
        ValueRef::Blob(bytes) => Ok(OsString::from_vec(bytes.to_vec()).into()),
        _ => row.get::<_, String>(column).map(PathBuf::from),
    }
}

/// Windows-1251 is a display and search hint for legacy Russian filenames.
/// Decode each component independently so valid UTF-8 parents remain intact.
pub fn display_path(path: &Path) -> Cow<'_, str> {
    if let Some(text) = path.to_str() {
        return Cow::Borrowed(text);
    }
    let mut display = String::new();
    for (i, part) in path
        .as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .enumerate()
    {
        if i != 0 {
            display.push('/');
        }
        if let Ok(text) = std::str::from_utf8(part) {
            display.push_str(text);
        } else if let Ok((converted, consumed)) = gtk::glib::convert(part, "UTF-8", "WINDOWS-1251")
            && consumed == part.len()
            && let Ok(text) = std::str::from_utf8(&converted)
        {
            display.push_str(text);
        } else {
            display.push_str(&gtk::glib::Uri::escape_bytes(part, None));
        }
    }
    Cow::Owned(display)
}

pub fn filesystem_root() -> Option<PathBuf> {
    Path::new("/.flatpak-info")
        .is_file()
        .then(|| PathBuf::from(HOST_ROOT))
}

fn split_path(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

fn resolve(path: &Path, prefix: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    ensure!(path.is_absolute(), "Укажите абсолютный путь к папке");
    let root = prefix.unwrap_or(Path::new("/"));
    let mut pending = split_path(path);
    let mut relative = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            relative.pop();
            continue;
        }
        let next = root.join(&relative).join(&part);
        if fs::symlink_metadata(&next)?.is_symlink() {
            links += 1;
            ensure!(links <= 40, "Цикл символических ссылок");
            let target = fs::read_link(next)?;
            if target.is_absolute() {
                relative.clear();
            }
            for part in split_path(&target).into_iter().rev() {
                pending.push_front(part);
            }
        } else {
            relative.push(part);
        }
    }
    Ok((Path::new("/").join(&relative), root.join(relative)))
}

#[derive(Debug)]
struct Mount {
    point: PathBuf,
    signature: String,
    kind: String,
}

fn mount_field(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn disk_uuids(prefix: Option<&Path>) -> HashMap<PathBuf, String> {
    let directory = Path::new("/dev/disk/by-uuid");
    let path = prefix.map_or_else(
        || directory.to_owned(),
        |root| root.join(directory.strip_prefix("/").unwrap()),
    );
    let Ok(entries) = fs::read_dir(path) else {
        return HashMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let uuid = entry.file_name().into_string().ok()?;
            let (_, device) = resolve(&directory.join(&uuid), prefix).ok()?;
            Some((device, uuid))
        })
        .collect()
}

fn read_mounts() -> Result<Vec<Mount>> {
    let table = fs::read_to_string("/proc/self/mountinfo")?;
    let prefix = filesystem_root();
    let devices = disk_uuids(prefix.as_deref());
    Ok(table
        .lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut right = right.split_whitespace();
            let mut left = left.split_whitespace().skip(3);
            let root = left.next()?;
            let point = left.next()?;
            let kind = right.next()?.to_owned();
            let source = right.next()?;
            let device = if source.starts_with("/dev/") && !devices.is_empty() {
                resolve(Path::new(&mount_field(source)), prefix.as_deref())
                    .ok()
                    .and_then(|(_, device)| devices.get(&device))
                    .map_or_else(|| source.to_owned(), |uuid| format!("UUID={uuid}"))
            } else {
                source.to_owned()
            };
            Some(Mount {
                point: PathBuf::from(mount_field(point)),
                signature: format!("{point} {root} {kind} {device}"),
                kind,
            })
        })
        .collect())
}

fn mount_for<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
}

fn fingerprint(metadata: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

pub fn database(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(4))?;
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -16384;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(connection)
}

pub fn initialize(path: &Path) -> Result<Connection> {
    fs::create_dir_all(path.parent().context("Нет папки индекса")?)?;
    let db = database(path)?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS sources (
            id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT UNIQUE NOT NULL,
            mount TEXT, state INTEGER NOT NULL DEFAULT 0, detail TEXT NOT NULL DEFAULT ''
         );
         CREATE TABLE IF NOT EXISTS exclusions (
            source INTEGER PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE, rules TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS scan_reports (
            owner INTEGER PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE, body TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS manual_sources (
            source INTEGER PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS last_scan (
            source INTEGER PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE,
            root TEXT NOT NULL, updated INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS archives (
            id INTEGER PRIMARY KEY, source INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            path TEXT NOT NULL, stamp TEXT NOT NULL, error TEXT NOT NULL DEFAULT '',
            UNIQUE(source, path)
         );
         CREATE INDEX IF NOT EXISTS archives_path ON archives(path);
         CREATE TABLE IF NOT EXISTS entries (
            id INTEGER PRIMARY KEY,
            archive INTEGER NOT NULL REFERENCES archives(id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL, path TEXT NOT NULL, folded TEXT NOT NULL,
            UNIQUE(archive, ordinal)
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS entry_search USING fts5(
            folded, content='entries', content_rowid='id', tokenize='trigram case_sensitive 1'
         );
         CREATE TRIGGER IF NOT EXISTS entry_insert AFTER INSERT ON entries BEGIN
            INSERT INTO entry_search(rowid,folded) VALUES(new.id,new.folded);
         END;
         CREATE TRIGGER IF NOT EXISTS entry_delete AFTER DELETE ON entries BEGIN
            INSERT INTO entry_search(entry_search,rowid,folded) VALUES('delete',old.id,old.folded);
         END;
         CREATE TABLE IF NOT EXISTS files (
            id INTEGER PRIMARY KEY,
            source INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            rel_path TEXT NOT NULL,
            folded TEXT NOT NULL,
            UNIQUE(source, path)
         );
         CREATE INDEX IF NOT EXISTS files_path ON files(path);
         CREATE VIRTUAL TABLE IF NOT EXISTS file_search USING fts5(
            folded, content='files', content_rowid='id', tokenize='trigram case_sensitive 1'
         );
         CREATE TRIGGER IF NOT EXISTS file_insert AFTER INSERT ON files BEGIN
            INSERT INTO file_search(rowid,folded) VALUES(new.id,new.folded);
         END;
         CREATE TRIGGER IF NOT EXISTS file_delete AFTER DELETE ON files BEGIN
            INSERT INTO file_search(file_search,rowid,folded) VALUES('delete',old.id,old.folded);
         END;
         CREATE TRIGGER IF NOT EXISTS file_update AFTER UPDATE OF folded ON files BEGIN
            INSERT INTO file_search(file_search,rowid,folded) VALUES('delete',old.id,old.folded);
            INSERT INTO file_search(rowid,folded) VALUES(new.id,new.folded);
         END;"
    )?;
    let version = db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
    if version == 0 {
        db.execute_batch("BEGIN IMMEDIATE;
            CREATE TRIGGER IF NOT EXISTS entry_update AFTER UPDATE OF folded ON entries BEGIN
                INSERT INTO entry_search(entry_search,rowid,folded) VALUES('delete',old.id,old.folded);
                INSERT INTO entry_search(rowid,folded) VALUES(new.id,new.folded);
            END;
            UPDATE entries SET folded=replace(folded,'ё','е') WHERE instr(folded,'ё')>0;
            PRAGMA user_version=1;
            COMMIT;")?;
    }
    if version < 2 {
        db.pragma_update(None, "user_version", 2)?;
    }
    Ok(db)
}

pub fn add_source(db: &Connection, path: &str) -> Result<i64> {
    ensure!(
        Path::new(path).is_absolute(),
        "Укажите абсолютный путь к папке"
    );
    db.execute("INSERT OR IGNORE INTO sources(path) VALUES (?)", [path])?;
    Ok(
        db.query_row("SELECT id FROM sources WHERE path=?", [path], |row| {
            row.get(0)
        })?,
    )
}

pub fn set_automatic(db: &Connection, id: i64, enabled: bool) -> Result<()> {
    let sql = if enabled {
        "DELETE FROM manual_sources WHERE source=?"
    } else {
        "INSERT OR IGNORE INTO manual_sources(source) VALUES (?)"
    };
    db.execute(sql, [id])?;
    Ok(())
}

pub fn sources(db: &Connection) -> Result<Vec<Source>> {
    let mut statement = db.prepare(
        "SELECT id, path, state, detail, updated, manual_sources.source IS NULL
        FROM sources LEFT JOIN last_scan ON last_scan.source=sources.id
        LEFT JOIN manual_sources ON manual_sources.source=sources.id ORDER BY path",
    )?;
    Ok(statement
        .query_map([], |row| {
            Ok(Source {
                id: row.get(0)?,
                path: row.get(1)?,
                state: row.get(2)?,
                detail: row.get(3)?,
                updated: row.get(4)?,
                automatic: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn status(db: &Connection, id: i64, state: i64, detail: &str) -> Result<()> {
    db.execute(
        "UPDATE sources SET state=?, detail=? WHERE id=?",
        params![state, detail, id],
    )?;
    Ok(())
}

pub fn mark_unmounted(db: &Connection) -> Result<bool> {
    let mounts: HashSet<_> = read_mounts()?
        .into_iter()
        .map(|mount| mount.signature)
        .collect();
    let mut query =
        db.prepare("SELECT id, mount FROM sources WHERE mount IS NOT NULL AND state!=2")?;
    let rows = query
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut changed = false;
    for (id, mount) in rows {
        if !mounts.contains(&mount) {
            status(db, id, OFFLINE, "Накопитель или сетевая папка отключены")?;
            changed = true;
        }
    }
    Ok(changed)
}

pub fn search(db: &Connection, query: &str, offset: i64) -> Result<(Vec<Hit>, bool)> {
    search_scoped(db, query, &SearchScope::default(), offset)
}

struct Heartbeat {
    path: PathBuf,
    tick: Cell<Instant>,
    pulse_calls: Cell<u32>,
    stat_calls: Cell<u32>,
}

impl Heartbeat {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            tick: Cell::new(Instant::now()),
            pulse_calls: Cell::new(0),
            stat_calls: Cell::new(0),
        }
    }

    fn pulse(&self) -> io::Result<()> {
        let n = self.pulse_calls.get();
        self.pulse_calls.set(n.wrapping_add(1));
        if n & 7 != 0 {
            return Ok(());
        }
        self.refresh(None)
    }

    fn update(&self, stats: Option<&report::Stats>) -> io::Result<()> {
        let n = self.stat_calls.get();
        self.stat_calls.set(n.wrapping_add(1));
        if n & 127 != 0 {
            return Ok(());
        }
        self.refresh(stats)
    }

    fn refresh(&self, stats: Option<&report::Stats>) -> io::Result<()> {
        if self.tick.get().elapsed() >= Duration::from_secs(2) {
            if let Some(stats) = stats {
                fs::write(
                    &self.path,
                    format!(
                        "Проверено файлов: {} · Папок: {} · Архивов: {}",
                        stats.files, stats.directories, stats.archives
                    ),
                )?;
            } else {
                File::options()
                    .create(true)
                    .append(true)
                    .open(&self.path)?
                    .set_modified(std::time::SystemTime::now())?;
            }
            self.tick.set(Instant::now());
        }
        Ok(())
    }
}

// Compact chunked bitset (512 bytes per 4,096 rowids) so rescans of huge disks
// track seen file IDs in ~150 KB per million files instead of keeping every path in RAM.
#[derive(Default)]
struct IdBitSet {
    blocks: HashMap<u64, [u64; 64]>,
}

impl IdBitSet {
    fn insert(&mut self, id: i64) {
        let Ok(n) = u64::try_from(id) else {
            return;
        };
        let block = self.blocks.entry(n >> 12).or_insert([0; 64]);
        block[((n >> 6) & 63) as usize] |= 1u64 << (n & 63);
    }

    fn contains(&self, id: i64) -> bool {
        let Ok(n) = u64::try_from(id) else {
            return false;
        };
        self.blocks
            .get(&(n >> 12))
            .is_some_and(|block| (block[((n >> 6) & 63) as usize] & (1u64 << (n & 63))) != 0)
    }
}

fn index_archive(
    db: &mut Connection,
    source: i64,
    logical: &Path,
    physical: &Path,
    format: ArchiveFormat,
    previous: Option<&(i64, String, String)>,
    heartbeat: &Heartbeat,
) -> Result<()> {
    let path = path_param(logical);
    let current = fingerprint(&fs::symlink_metadata(physical)?);
    if let Some((_, stamp, error)) = previous
        && *stamp == current
        && error.is_empty()
    {
        return Ok(());
    }

    let outcome: Result<()> = (|| {
        let transaction = db.transaction()?;
        let archive_id: i64 = transaction.query_row(
            "INSERT INTO archives(source, path, stamp) VALUES (?, ?, ?)
             ON CONFLICT(source,path) DO UPDATE SET stamp=excluded.stamp, error='' RETURNING id",
            params![source, path, current],
            |row| row.get(0),
        )?;
        transaction.execute("DELETE FROM entries WHERE archive=?", [archive_id])?;
        let stamp = {
            let mut insert = transaction.prepare(
                "INSERT INTO entries(archive, ordinal, path, folded) VALUES (?, ?, ?, ?)",
            )?;
            archive::stream_entries(physical, format, heartbeat, |ordinal, name, folded| {
                insert.execute(params![archive_id, ordinal, name, folded])?;
                Ok(())
            })?
        };
        if stamp != current {
            transaction.execute(
                "UPDATE archives SET stamp=? WHERE id=?",
                params![stamp, archive_id],
            )?;
        }
        transaction.commit()?;
        Ok(())
    })();
    if let Err(error) = outcome {
        let message = format!("Архив недоступен для чтения: {error}");
        db.execute(
            "INSERT INTO archives(source, path, stamp, error) VALUES (?, ?, ?, ?)
             ON CONFLICT(source,path) DO UPDATE SET error=excluded.error",
            params![source, path, current, message],
        )?;
        return Err(error);
    }
    Ok(())
}

pub fn scan(
    db: &mut Connection,
    source: i64,
    prefix: Option<&Path>,
    heartbeat: &Path,
) -> Result<()> {
    let sql_progress = Heartbeat::new(heartbeat);
    db.progress_handler(10_000, Some(move || sql_progress.pulse().is_err()));
    let result = scan_source(db, source, prefix, heartbeat);
    db.progress_handler(0, None::<fn() -> bool>);
    result
}

fn flush_files(
    db: &mut Connection,
    source: i64,
    pending: &mut Vec<(PathBuf, String, String)>,
    mut seen: Option<&mut IdBitSet>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let transaction = db.transaction()?;
    if let Some(seen) = seen.as_deref_mut() {
        let mut insert = transaction.prepare(
            "INSERT INTO files(source, path, rel_path, folded) VALUES (?, ?, ?, ?)
             ON CONFLICT(source, path) DO UPDATE SET rel_path=excluded.rel_path, folded=excluded.folded
             RETURNING id",
        )?;
        for (path, rel_path, folded) in pending.drain(..) {
            let id: i64 = insert.query_row(
                params![source, path_param(&path), rel_path, folded],
                |row| row.get(0),
            )?;
            seen.insert(id);
        }
    } else {
        let mut insert = transaction.prepare(
            "INSERT INTO files(source, path, rel_path, folded) VALUES (?, ?, ?, ?)
             ON CONFLICT(source, path) DO UPDATE SET rel_path=excluded.rel_path, folded=excluded.folded",
        )?;
        for (path, rel_path, folded) in pending.drain(..) {
            insert.execute(params![source, path_param(&path), rel_path, folded])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn lookup_file(
    db: &Connection,
    source: i64,
    path: &Path,
) -> rusqlite::Result<Option<(i64, String)>> {
    let mut query =
        db.prepare_cached("SELECT id, rel_path FROM files WHERE source=? AND path=?")?;
    query
        .query_row(params![source, path_param(path)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
}

fn scan_source(
    db: &mut Connection,
    source: i64,
    prefix: Option<&Path>,
    heartbeat: &Path,
) -> Result<()> {
    let (path, saved_mount): (String, Option<String>) = db.query_row(
        "SELECT path, mount FROM sources WHERE id=?",
        [source],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mounts = read_mounts()?;
    if let Some(saved) = &saved_mount {
        if !mounts.iter().any(|mount| &mount.signature == saved) {
            return status(
                db,
                source,
                OFFLINE,
                "Накопитель или сетевая папка отключены",
            );
        }
    }
    let root = resolve(Path::new(&path), prefix);
    let (logical, physical) = match root {
        Ok(paths) => paths,
        Err(error) => return status(db, source, OFFLINE, &format!("Папка недоступна: {error}")),
    };
    let root_meta = match fs::metadata(&physical) {
        Ok(meta) if meta.is_dir() => meta,
        _ => return status(db, source, OFFLINE, "Папка недоступна"),
    };
    let mount = mount_for(&mounts, &physical).context("Точка монтирования не найдена")?;
    if saved_mount
        .as_ref()
        .is_some_and(|saved| *saved != mount.signature)
    {
        return status(db, source, OFFLINE, "В этом пути теперь другой накопитель");
    }
    ensure!(
        !VIRTUAL.contains(&mount.kind.as_str()),
        "Выберите папку с файлами"
    );
    db.execute(
        "UPDATE sources SET mount=? WHERE id=?",
        params![mount.signature, source],
    )?;
    let excluded: HashSet<&Path> = mounts
        .iter()
        .filter(|child| child.point != mount.point && child.point.starts_with(&physical))
        .map(|child| child.point.as_path())
        .collect();
    let mut stack = vec![(logical.clone(), physical.clone())];
    let mut gaps = HashSet::new();
    let mut known_archives: HashMap<PathBuf, (i64, String, String)> = {
        let mut query = db.prepare("SELECT path, id, stamp, error FROM archives WHERE source=?")?;
        query
            .query_map([source], |row| {
                Ok((
                    read_path(row, 0)?,
                    (
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    let had_files: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM files WHERE source=?)",
        [source],
        |row| row.get(0),
    )?;
    let mut seen_files = IdBitSet::default();
    let mut pending_files = Vec::new();
    let started = Instant::now();
    let mut stats = report::Stats::default();
    let rules = report::Rules::parse(Path::new(&path), &report::exclusions(db, source)?)?;
    let mut scanned_root = false;
    fs::write(heartbeat, b"")?;
    let progress = Heartbeat::new(heartbeat);

    while let Some((mut logical_buf, mut physical_buf)) = stack.pop() {
        progress.update(Some(&stats))?;
        let directory = match fs::read_dir(&physical_buf) {
            Ok(dir) => dir,
            Err(error) => {
                stats.problem(&logical_buf, &error.into());
                gaps.insert(logical_buf);
                continue;
            }
        };
        scanned_root = true;
        stats.directories += 1;
        for entry in directory {
            progress.update(Some(&stats))?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    stats.problem(&logical_buf, &error.into());
                    gaps.insert(logical_buf.clone());
                    continue;
                }
            };
            let file_name = entry.file_name();
            physical_buf.push(&file_name);
            logical_buf.push(&file_name);
            let step: Result<()> = (|| {
                if !excluded.is_empty() && excluded.contains(physical_buf.as_path()) {
                    stats.mount(&logical_buf);
                    return Ok(());
                }
                let relative = logical_buf.strip_prefix(&logical)?;
                if rules.matches(relative) {
                    stats.exclude(&logical_buf);
                    return Ok(());
                }
                let kind = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(error) => {
                        stats.problem(&logical_buf, &error.into());
                        gaps.insert(logical_buf.clone());
                        return Ok(());
                    }
                };
                if kind.is_dir() {
                    stack.push((logical_buf.clone(), physical_buf.clone()));
                } else if kind.is_file() {
                    stats.files += 1;
                    let rel_text = display_path(relative);
                    if logical_buf.to_str().is_none() {
                        stats.legacy_path(&logical_buf);
                    }
                    if had_files
                        && let Some((id, old_rel)) = lookup_file(db, source, &logical_buf)?
                        && old_rel == rel_text
                    {
                        seen_files.insert(id);
                    } else {
                        pending_files.push((
                            logical_buf.clone(),
                            rel_text.into_owned(),
                            fold(&display_path(&logical_buf)),
                        ));
                        if pending_files.len() >= 4096 {
                            flush_files(
                                db,
                                source,
                                &mut pending_files,
                                had_files.then_some(&mut seen_files),
                            )?;
                        }
                    }
                    let Some(format) = detect_archive(&physical_buf) else {
                        return Ok(());
                    };
                    stats.archives += 1;
                    let previous = known_archives.remove(&logical_buf);
                    if let Err(error) = index_archive(
                        db,
                        source,
                        &logical_buf,
                        &physical_buf,
                        format,
                        previous.as_ref(),
                        &progress,
                    ) {
                        stats.problem(&logical_buf, &error);
                    }
                }
                Ok(())
            })();
            physical_buf.pop();
            logical_buf.pop();
            step?;
        }
    }

    let still_mounted = mount_for(&read_mounts()?, &physical)
        .is_some_and(|current| current.signature == mount.signature);
    let same_root = fs::metadata(&physical)
        .is_ok_and(|meta| meta.dev() == root_meta.dev() && meta.ino() == root_meta.ino());
    if !still_mounted || !same_root {
        return status(
            db,
            source,
            OFFLINE,
            "Папка стала недоступна во время сканирования",
        );
    }

    flush_files(
        db,
        source,
        &mut pending_files,
        had_files.then_some(&mut seen_files),
    )?;

    let transaction = db.transaction()?;
    {
        if scanned_root && !known_archives.is_empty() {
            let mut delete = transaction.prepare("DELETE FROM archives WHERE id=?")?;
            for (path, (id, _, _)) in known_archives {
                progress.update(Some(&stats))?;
                if gaps.is_empty() || !path.ancestors().any(|parent| gaps.contains(parent)) {
                    delete.execute([id])?;
                }
            }
        }
        if had_files && scanned_root {
            let mut to_delete = Vec::new();
            {
                let mut existing =
                    transaction.prepare("SELECT id, path FROM files WHERE source=?")?;
                let mut rows = existing.query([source])?;
                while let Some(row) = rows.next()? {
                    progress.update(Some(&stats))?;
                    let id: i64 = row.get(0)?;
                    if seen_files.contains(id) {
                        continue;
                    }
                    if !gaps.is_empty() {
                        let path = read_path(row, 1)?;
                        if path.ancestors().any(|parent| gaps.contains(parent)) {
                            continue;
                        }
                    }
                    to_delete.push(id);
                }
            }
            if !to_delete.is_empty() {
                let mut delete_file = transaction.prepare("DELETE FROM files WHERE id=?")?;
                for id in to_delete {
                    progress.update(Some(&stats))?;
                    delete_file.execute([id])?;
                }
            }
        }
    }
    stats.elapsed = started.elapsed();
    stats.save(&transaction, source)?;
    let (state, detail) = if stats.errors + stats.denied > 0 {
        (PARTIAL, stats.summary())
    } else {
        (ONLINE, String::new())
    };
    if scanned_root {
        transaction.execute(
            "INSERT INTO last_scan(source,root,updated) VALUES (?,?,unixepoch())
         ON CONFLICT(source) DO UPDATE SET root=excluded.root, updated=excluded.updated",
            params![source, path_param(&logical)],
        )?;
    }
    status(
        &transaction,
        source,
        if scanned_root { state } else { OFFLINE },
        &detail,
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn member_basename(member: &str) -> &str {
    member
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && *name != "." && *name != ".." && !name.contains('\0'))
        .unwrap_or("file")
}

pub fn extract(
    archive: &Path,
    ordinal: usize,
    member: &str,
    stamp: &str,
    prefix: Option<&Path>,
    destination: &Path,
) -> Result<()> {
    let format = detect_archive(archive).context("Неподдерживаемый формат архива")?;
    let (_, physical) = resolve(archive, prefix)?;
    archive::extract_member(&physical, format, ordinal, member, stamp, destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_reader_refreshes_watchdog_during_one_archive() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path)?);
        zip.start_file("file", zip::write::SimpleFileOptions::default())?;
        zip.finish()?;
        let heartbeat = Heartbeat::new(&temp.path().join("heartbeat"));
        heartbeat.tick.set(Instant::now() - Duration::from_secs(3));
        let file = File::open(path)?;
        let archive = zip::ZipArchive::new(archive::ArchiveReader {
            file: &file,
            heartbeat: &heartbeat,
        })?;
        assert_eq!(archive.len(), 1);
        assert!(heartbeat.path.is_file());
        Ok(())
    }

    #[test]
    fn id_bitset_handles_chunk_boundaries_and_invalid_ids() {
        let mut set = IdBitSet::default();
        for id in [1, 63, 64, 4095, 4096, 4097, 1_000_000] {
            set.insert(id);
        }
        for id in [1, 63, 64, 4095, 4096, 4097, 1_000_000] {
            assert!(set.contains(id), "missing id {id}");
        }
        for id in [-5, 0, 2, 62, 65, 4094, 4098, 999_999] {
            assert!(!set.contains(id), "unexpected id {id}");
        }
        set.insert(-1);
        assert!(!set.contains(-1));
    }

    #[test]
    fn fold_ascii_fast_path_matches_unicode_folding() {
        assert_eq!(fold("Reports/2025/DOC.PDF"), "reports/2025/doc.pdf");
        assert_eq!(fold("Отчёт/Ёлка.TXT"), "отчет/елка.txt");
    }
}

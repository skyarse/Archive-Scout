use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use zip::ZipArchive;

pub mod catalog;
pub mod disk;
pub mod query;
pub mod report;
pub mod snapshots;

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
    pub archive: String,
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
    connection.pragma_update(None, "foreign_keys", "ON")?;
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
}

impl Heartbeat {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            tick: Cell::new(Instant::now()),
        }
    }

    fn pulse(&self) -> io::Result<()> {
        self.update(None)
    }

    fn update(&self, stats: Option<&report::Stats>) -> io::Result<()> {
        if self.tick.get().elapsed() >= Duration::from_secs(2) {
            if let Some(stats) = stats {
                fs::write(
                    &self.path,
                    format!(
                        "Проверено файлов: {} · Папок: {} · ZIP: {}",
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

// A large ZIP can spend the entire watchdog interval reading its central directory.
struct ArchiveReader<'a> {
    file: &'a File,
    heartbeat: &'a Heartbeat,
}

impl Read for ArchiveReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.heartbeat.pulse()?;
        Ok(n)
    }
}

impl Seek for ArchiveReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

fn read_entries(
    path: &Path,
    heartbeat: &Heartbeat,
) -> Result<(String, Vec<(usize, String, String)>)> {
    let file = File::open(path)?;
    let before = fingerprint(&file.metadata()?);
    let archive = ZipArchive::new(ArchiveReader {
        file: &file,
        heartbeat,
    })?;
    let mut entries = Vec::with_capacity(archive.len());
    for (ordinal, name) in archive.file_names().enumerate() {
        let name = name?;
        heartbeat.pulse()?;
        if !name.ends_with(['/', '\\']) {
            let name = name.replace('\\', "/");
            entries.push((ordinal, name.clone(), fold(&name)));
        }
    }
    ensure!(
        before == fingerprint(&file.metadata()?) && before == fingerprint(&fs::metadata(path)?),
        "Архив изменился во время чтения"
    );
    Ok((before, entries))
}

fn index_archive(
    db: &mut Connection,
    source: i64,
    logical: &Path,
    physical: &Path,
    heartbeat: &Heartbeat,
) -> Result<()> {
    let path = text_path(logical)?;
    let current = fingerprint(&fs::symlink_metadata(physical)?);
    let previous: Option<(i64, String, String)> = db
        .query_row(
            "SELECT id, stamp, error FROM archives WHERE source=? AND path=?",
            params![source, path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((_, stamp, error)) = &previous {
        if *stamp == current && error.is_empty() {
            return Ok(());
        }
    }

    let (stamp, entries) = match read_entries(physical, heartbeat) {
        Ok(index) => index,
        Err(error) => {
            let message = format!("Архив недоступен для чтения: {error}");
            db.execute(
                "INSERT INTO archives(source, path, stamp, error) VALUES (?, ?, ?, ?)
                ON CONFLICT(source,path) DO UPDATE SET error=excluded.error",
                params![source, path, current, message],
            )?;
            return Err(error);
        }
    };
    let transaction = db.transaction()?;
    let archive_id: i64 = transaction.query_row(
        "INSERT INTO archives(source, path, stamp) VALUES (?, ?, ?)
         ON CONFLICT(source,path) DO UPDATE SET stamp=excluded.stamp, error='' RETURNING id",
        params![source, path, stamp],
        |row| row.get(0),
    )?;
    transaction.execute("DELETE FROM entries WHERE archive=?", [archive_id])?;
    {
        let mut insert = transaction
            .prepare("INSERT INTO entries(archive, ordinal, path, folded) VALUES (?, ?, ?, ?)")?;
        for (ordinal, name, folded) in entries {
            insert.execute(params![archive_id, ordinal, name, folded])?;
        }
    }
    transaction.commit()?;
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
    pending: &mut Vec<(String, String, String)>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let transaction = db.transaction()?;
    {
        let mut insert = transaction.prepare(
            "INSERT INTO files(source, path, rel_path, folded) VALUES (?, ?, ?, ?)
             ON CONFLICT(source, path) DO UPDATE SET rel_path=excluded.rel_path, folded=excluded.folded",
        )?;
        for (path, rel_path, folded) in pending.drain(..) {
            insert.execute(params![source, path, rel_path, folded])?;
        }
    }
    transaction.commit()?;
    Ok(())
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
    let excluded: HashSet<_> = mounts
        .iter()
        .filter(|child| child.point != mount.point && child.point.starts_with(&physical))
        .map(|child| &child.point)
        .collect();
    let mut stack = vec![(logical.clone(), physical.clone())];
    let mut gaps = HashSet::new();
    let mut seen = HashSet::new();
    let mut stale_files: HashMap<String, (i64, String)> = {
        let mut existing = db.prepare("SELECT path, id, rel_path FROM files WHERE source=?")?;
        existing
            .query_map([source], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, String>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut pending_files: Vec<(String, String, String)> = Vec::new();
    let started = Instant::now();
    let mut stats = report::Stats::default();
    let rules = report::Rules::parse(Path::new(&path), &report::exclusions(db, source)?)?;
    let mut scanned_root = false;
    fs::write(heartbeat, b"")?;
    let progress = Heartbeat::new(heartbeat);

    while let Some((logical_dir, physical_dir)) = stack.pop() {
        progress.update(Some(&stats))?;
        let directory = match fs::read_dir(&physical_dir) {
            Ok(dir) => dir,
            Err(error) => {
                stats.problem(&logical_dir, &error.into());
                gaps.insert(logical_dir);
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
                    stats.problem(&logical_dir, &error.into());
                    gaps.insert(logical_dir.clone());
                    continue;
                }
            };
            let file = entry.path();
            let name = logical_dir.join(entry.file_name());
            if excluded.contains(&file) {
                stats.mount(&name);
                continue;
            }
            let relative = name.strip_prefix(&logical)?;
            if rules.matches(relative) {
                stats.exclude(&name);
                continue;
            }
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    stats.problem(&name, &error.into());
                    gaps.insert(name);
                    continue;
                }
            };
            if kind.is_dir() {
                stack.push((name, file));
            } else if kind.is_file() {
                stats.files += 1;
                if let (Some(text), Some(rel_text)) = (name.to_str(), relative.to_str()) {
                    let unchanged = stale_files
                        .remove(text)
                        .is_some_and(|(_, old_rel)| old_rel == rel_text);
                    if !unchanged {
                        pending_files.push((text.to_owned(), rel_text.to_owned(), fold(text)));
                        if pending_files.len() >= 4096 {
                            flush_files(db, source, &mut pending_files)?;
                        }
                    }
                }
                if !file
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                {
                    continue;
                }
                stats.archives += 1;
                if let Some(text) = name.to_str() {
                    seen.insert(text.to_owned());
                }
                if let Err(error) = index_archive(db, source, &name, &file, &progress) {
                    stats.problem(&name, &error);
                }
            }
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

    flush_files(db, source, &mut pending_files)?;

    let transaction = db.transaction()?;
    {
        let known = {
            let mut entries = transaction.prepare("SELECT id,path FROM archives WHERE source=?")?;
            entries
                .query_map([source], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut delete = transaction.prepare("DELETE FROM archives WHERE id=?")?;
        for (id, path) in known {
            progress.update(Some(&stats))?;
            if scanned_root
                && !seen.contains(&path)
                && !Path::new(&path)
                    .ancestors()
                    .any(|parent| gaps.contains(parent))
            {
                delete.execute([id])?;
            }
        }
        let mut delete_file = transaction.prepare("DELETE FROM files WHERE id=?")?;
        for (path, (id, _)) in stale_files {
            progress.update(Some(&stats))?;
            if scanned_root
                && !Path::new(&path)
                    .ancestors()
                    .any(|parent| gaps.contains(parent))
            {
                delete_file.execute([id])?;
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
            params![source, text_path(&logical)?],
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
    let (_, archive) = resolve(archive, prefix)?;
    let file = File::open(&archive)?;
    ensure!(
        fingerprint(&file.metadata()?) == stamp,
        "Архив изменился. Обновите индекс"
    );
    let mut zip = ZipArchive::new(&file)?;
    let entry = match zip.by_index(ordinal) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::UnsupportedArchive(message)) => {
            bail!("Файл защищён паролем или использует неподдерживаемое сжатие: {message}")
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        entry.name()?.replace('\\', "/") == member && !entry.is_dir() && !entry.is_symlink(),
        "Выбранный элемент не является обычным файлом"
    );
    let size = entry.size();
    let mut output =
        tempfile::NamedTempFile::new_in(destination.parent().context("Нет папки назначения")?)?;
    let copied = io::copy(&mut entry.take(size.saturating_add(1)), &mut output)?;
    ensure!(copied == size, "Размер извлечённого файла не совпадает");
    ensure!(
        fingerprint(&file.metadata()?) == stamp && fingerprint(&fs::metadata(archive)?) == stamp,
        "Архив изменился во время извлечения"
    );
    output.flush()?;
    output.persist_noclobber(destination)?;
    Ok(())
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
        let archive = ZipArchive::new(ArchiveReader {
            file: &file,
            heartbeat: &heartbeat,
        })?;
        assert_eq!(archive.len(), 1);
        assert!(heartbeat.path.is_file());
        Ok(())
    }
}

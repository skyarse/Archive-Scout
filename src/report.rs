use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct Rules {
    names: BTreeSet<PathBuf>,
    paths: BTreeSet<PathBuf>,
}

impl Rules {
    pub fn parse(root: &Path, text: &str) -> Result<Self> {
        let mut rules = Self::default();
        for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let path = Path::new(line);
            ensure!(
                !path
                    .components()
                    .any(|part| matches!(part, Component::ParentDir)),
                "В исключениях нельзя использовать «..»"
            );
            if path.is_absolute() {
                let relative = path
                    .strip_prefix(root)
                    .ok()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("Путь должен находиться внутри выбранной папки — {line}")
                    })?;
                rules.paths.insert(relative.to_owned());
            } else {
                ensure!(
                    path.file_name() == Some(path.as_os_str()),
                    "Укажите одно имя или полный путь — {line}"
                );
                rules.names.insert(path.to_owned());
            }
        }
        Ok(rules)
    }

    pub fn matches(&self, relative: &Path) -> bool {
        self.paths.contains(relative)
            || relative
                .file_name()
                .is_some_and(|name| self.names.contains(Path::new(name)))
    }

    pub fn scope(&self) -> String {
        if self.names.is_empty() && self.paths.is_empty() {
            return String::new();
        }
        // Both sets are sorted, so reordering or repeating a rule preserves comparability.
        format!("|names={:?}|paths={:?}", self.names, self.paths)
    }
}

pub fn exclusions(db: &Connection, id: i64) -> rusqlite::Result<String> {
    Ok(db
        .query_row("SELECT rules FROM exclusions WHERE source=?", [id], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or_default())
}

pub fn set_exclusions(db: &Connection, id: i64, text: &str) -> Result<()> {
    let path: String = db.query_row("SELECT path FROM sources WHERE id=?", [id], |row| {
        row.get(0)
    })?;
    Rules::parse(Path::new(&path), text)?;
    db.execute("INSERT INTO exclusions(source,rules) VALUES(?,?) ON CONFLICT(source) DO UPDATE SET rules=excluded.rules",params![id,text])?;
    Ok(())
}

#[derive(Default, Debug)]
pub struct Stats {
    pub files: u64,
    pub directories: u64,
    pub archives: u64,
    pub denied: u64,
    pub errors: u64,
    pub legacy: u64,
    pub legacy_log: String,
    pub excluded: u64,
    pub mounts: u64,
    pub elapsed: Duration,
    pub log: String,
    pub separate: String,
    pub ignored: String,
}

// Keep exact totals, but bound the amount of text sent to SQLite and GTK on large trees.
const LOG_LIMIT: u64 = 2000;

impl Stats {
    pub fn problem(&mut self, path: &Path, error: &anyhow::Error) {
        let denied = error.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        });
        if denied {
            self.denied += 1;
        } else {
            self.errors += 1;
        }
        if self.denied + self.errors <= LOG_LIMIT {
            if denied {
                let _ = writeln!(self.log, "Нет доступа  ·  {}", crate::display_path(path));
            } else {
                let _ = writeln!(
                    self.log,
                    "Ошибка  ·  {}  —  {error:#}",
                    crate::display_path(path)
                );
            }
        }
    }

    pub fn legacy_path(&mut self, path: &Path) {
        self.legacy += 1;
        if self.legacy <= LOG_LIMIT {
            let _ = writeln!(
                self.legacy_log,
                "Путь не в UTF-8  ·  {}  ·  {path:?}",
                crate::display_path(path)
            );
        }
    }

    pub fn mount(&mut self, path: &Path) {
        self.mounts += 1;
        if self.mounts <= LOG_LIMIT {
            let _ = writeln!(
                self.separate,
                "Отдельная точка монтирования  ·  {}",
                crate::display_path(path)
            );
        }
    }

    pub fn exclude(&mut self, path: &Path) {
        self.excluded += 1;
        if self.excluded <= LOG_LIMIT {
            let _ = writeln!(self.ignored, "Исключено  ·  {}", crate::display_path(path));
        }
    }

    pub fn summary(&self) -> String {
        match (self.denied, self.errors) {
            (0, 0) => "Проверка завершена".into(),
            (n, 0) => format!("Нет доступа: {n}"),
            (0, n) => format!("Ошибок: {n}"),
            (d, e) => format!("Нет доступа: {d} · Ошибок: {e}"),
        }
    }

    pub fn save(&self, db: &Connection, id: i64) -> rusqlite::Result<()> {
        let mut text = format!(
            "Файлов: {}    Папок: {}    Архивов: {}    Время: {:.1} с\nНет доступа: {} · Ошибок: {}\nИсключено по правилам: {}    Отдельных точек монтирования: {}\n",
            self.files,
            self.directories,
            self.archives,
            self.elapsed.as_secs_f64(),
            self.denied,
            self.errors,
            self.excluded,
            self.mounts,
        );
        if self.denied + self.errors > 0 {
            text.push_str("\nЧасть данных недоступна. Результаты могут быть неполными.\n");
        }
        if self.legacy > 0 {
            let _ = writeln!(
                text,
                "Файлов с путём не в UTF-8: {}. Они добавлены в поиск.\nИмена показаны в Windows-1251, где возможно. Исходные имена на диске не изменены.",
                self.legacy
            );
        }
        for (total, entries) in [
            (self.denied + self.errors, &self.log),
            (self.mounts, &self.separate),
            (self.excluded, &self.ignored),
            (self.legacy, &self.legacy_log),
        ] {
            if !entries.is_empty() {
                text.push('\n');
                text.push_str(entries);
                if total > LOG_LIMIT {
                    let _ = writeln!(text, "Ещё {} записей не показано.", total - LOG_LIMIT);
                }
            }
        }
        db.execute(
            "INSERT OR REPLACE INTO scan_reports(owner,body) VALUES (?,?)",
            params![id, text],
        )?;
        Ok(())
    }
}

pub fn read(db: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT body FROM scan_reports WHERE owner=?", [id], |row| {
        row.get(0)
    })
    .optional()
}

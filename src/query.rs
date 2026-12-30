use crate::{Hit, HitKind, PAGE_SIZE, display_path, path_key, read_path};
use anyhow::{Result, ensure};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfc()
        .case_fold()
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect()
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    #[default]
    All,
    Files,
    Archives,
}

#[derive(Default, Clone)]
pub struct SearchScope {
    pub source: Option<i64>,
    pub archive: Option<PathBuf>,
    pub kind: SearchKind,
}

#[derive(Default)]
pub struct NameQuery {
    words: Vec<String>,
    extensions: Vec<String>,
}

impl NameQuery {
    pub fn parse(text: &str) -> Result<Self> {
        let mut query = Self::default();
        for token in fold(text).replace('\\', "/").split_whitespace() {
            if let Some(ext) = token.strip_prefix("*.").filter(|ext| !ext.is_empty()) {
                let ext = format!(".{ext}");
                if !query.extensions.contains(&ext) {
                    query.extensions.push(ext);
                }
            } else if !query.words.iter().any(|word| word == token) {
                query.words.push(token.to_owned());
            }
            ensure!(
                query.words.len() + query.extensions.len() <= 32,
                "Сократите запрос до 32 слов и расширений"
            );
        }
        Ok(query)
    }

    pub fn matches_path(&self, path: &str) -> bool {
        let path = fold(path);
        self.words.iter().all(|word| path.contains(word))
            && (self.extensions.is_empty() || self.extensions.iter().any(|ext| path.ends_with(ext)))
    }
}

pub fn search_scoped(
    db: &Connection,
    text: &str,
    scope: &SearchScope,
    offset: i64,
) -> Result<(Vec<Hit>, bool)> {
    if text.trim().is_empty() && scope.archive.is_none() {
        return Ok((Vec::new(), false));
    }
    let query = NameQuery::parse(text)?;
    db.create_scalar_function(
        "scout_fold",
        1,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| match ctx.get_raw(0) {
            ValueRef::Blob(bytes) => Ok(fold(&display_path(Path::new(OsStr::from_bytes(bytes))))),
            _ => Ok(fold(&ctx.get::<String>(0)?)),
        },
    )?;
    let words = query.words.join(" ");
    let first = query.words.first().cloned().unwrap_or_default();
    // Build the sort key once per match, even for broad extension-only searches.
    db.create_scalar_function(
        "scout_order",
        1,
        FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let path: String = ctx.get(0)?;
            let name = path.rsplit('/').next().unwrap_or_default();
            let rank = if name == words {
                0
            } else if name.starts_with(&first) {
                1
            } else if name.contains(&first) {
                2
            } else {
                3
            };
            Ok(format!("{rank}{name}"))
        },
    )?;

    let include_archives =
        scope.archive.is_some() || matches!(scope.kind, SearchKind::All | SearchKind::Archives);
    let include_files =
        scope.archive.is_none() && matches!(scope.kind, SearchKind::All | SearchKind::Files);

    let mut arguments = Vec::<Value>::new();
    let mut bind = |value| {
        arguments.push(value);
        format!("?{}", arguments.len())
    };
    let mut branches = Vec::new();

    if include_archives {
        let mut filters = vec!["1".to_owned()];
        if let Some(id) = scope.source {
            filters.push(format!("s.id={}", bind(id.into())));
        }
        if let Some(archive) = &scope.archive {
            // The snapshot shows the selected alias, while ZIPs use resolved paths.
            // Look up the last scanned root so browsing works offline too.
            let roots: Option<(String, PathBuf)> = db
                .query_row(
                    "SELECT path, root FROM sources JOIN last_scan ON source=id WHERE id=?",
                    [scope.source],
                    |row| Ok((row.get(0)?, read_path(row, 1)?)),
                )
                .optional()?;
            let path = roots
                .and_then(|(alias, root)| {
                    let relative = archive.strip_prefix(alias).ok()?;
                    Some(root.join(relative))
                })
                .unwrap_or_else(|| archive.clone());
            filters.push(format!("a.path={}", bind(path_key(&path).try_into()?)));
        }
        for word in &query.words {
            let needle = bind(word.clone().into());
            let inside = if word.chars().count() >= 3 {
                let phrase = bind(format!("\"{}\"", word.replace('"', "\"\"")).into());
                format!(
                    "e.id IN (SELECT rowid FROM entry_search WHERE entry_search MATCH {phrase})"
                )
            } else {
                format!("instr(e.folded, {needle})>0")
            };
            filters.push(format!(
                "({inside} OR e.archive IN (SELECT id FROM archives WHERE instr(scout_fold(path), {needle})>0))"
            ));
        }
        if !query.extensions.is_empty() {
            let possibilities: Vec<_> = query
                .extensions
                .iter()
                .map(|ext| {
                    let needle = bind(ext.clone().into());
                    format!("substr(e.folded,-length({needle}))={needle}")
                })
                .collect();
            filters.push(format!("({})", possibilities.join(" OR ")));
        }
        let condition = filters.join(" AND ");
        // A single source has unique archive paths. Avoid a full window sort unless
        // two indexed sources actually contain the same archive.
        let overlap = scope.source.is_none()
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM archives a JOIN archives b ON b.path=a.path AND b.id>a.id)",
                [],
                |row| row.get::<_, bool>(0),
            )?;
        let dedup = if overlap {
            "row_number() OVER (
                    PARTITION BY a.path, e.ordinal, e.path
                    ORDER BY CASE WHEN a.error!='' THEN 4 WHEN s.state=1 THEN 0
                                  WHEN s.state=3 THEN 1 ELSE 2 END, s.id
                )"
        } else {
            "1"
        };
        branches.push(format!(
            "SELECT kind, archive, member, ordinal, stamp, folded, source_path, state, detail FROM (
                SELECT 0 AS kind, a.path AS archive, e.path AS member, e.ordinal AS ordinal,
                    a.stamp AS stamp, e.folded AS folded, s.path AS source_path,
                    CASE WHEN a.error!='' AND s.state!=2 THEN 3 ELSE s.state END AS state,
                    CASE WHEN s.state=2 OR a.error='' THEN s.detail ELSE a.error END AS detail,
                    {dedup} AS rank
                FROM entries e JOIN archives a ON e.archive=a.id JOIN sources s ON a.source=s.id
                WHERE {condition}
            ) WHERE rank=1"
        ));
    }

    if include_files {
        let mut filters = vec!["1".to_owned()];
        if let Some(id) = scope.source {
            filters.push(format!("s.id={}", bind(id.into())));
        }
        for word in &query.words {
            if word.chars().count() >= 3 {
                let phrase = bind(format!("\"{}\"", word.replace('"', "\"\"")).into());
                filters.push(format!(
                    "f.id IN (SELECT rowid FROM file_search WHERE file_search MATCH {phrase})"
                ));
            } else {
                let needle = bind(word.clone().into());
                filters.push(format!("instr(f.folded, {needle})>0"));
            }
        }
        if !query.extensions.is_empty() {
            let possibilities: Vec<_> = query
                .extensions
                .iter()
                .map(|ext| {
                    let needle = bind(ext.clone().into());
                    format!("substr(f.folded,-length({needle}))={needle}")
                })
                .collect();
            filters.push(format!("({})", possibilities.join(" OR ")));
        }
        let condition = filters.join(" AND ");
        let overlap = scope.source.is_none()
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM files a JOIN files b ON b.path=a.path AND b.id>a.id)",
                [],
                |row| row.get::<_, bool>(0),
            )?;
        let dedup = if overlap {
            "row_number() OVER (
                    PARTITION BY f.path
                    ORDER BY CASE WHEN s.state=1 THEN 0 WHEN s.state=3 THEN 1 ELSE 2 END, s.id
                )"
        } else {
            "1"
        };
        branches.push(format!(
            "SELECT kind, archive, member, ordinal, stamp, folded, source_path, state, detail FROM (
                SELECT 1 AS kind, f.path AS archive, f.rel_path AS member, 0 AS ordinal,
                    '' AS stamp, f.folded AS folded, s.path AS source_path,
                    s.state AS state, s.detail AS detail,
                    {dedup} AS rank
                FROM files f JOIN sources s ON f.source=s.id
                WHERE {condition}
            ) WHERE rank=1"
        ));
    }

    let limit = bind((PAGE_SIZE + 1).into());
    let skip = bind(offset.max(0).into());
    let combined = branches.join(" UNION ALL ");
    let sql = format!(
        "SELECT kind, archive, member, ordinal, stamp, state, detail, source_path
         FROM ({combined})
         ORDER BY scout_order(folded), kind DESC, archive, member, ordinal
         LIMIT {limit} OFFSET {skip}"
    );
    let mut statement = db.prepare_cached(&sql)?;
    let mut hits = statement
        .query_map(params_from_iter(arguments), |row| {
            let kind = if row.get::<_, i64>(0)? == 1 {
                HitKind::File
            } else {
                HitKind::ArchiveMember
            };
            Ok(Hit {
                kind,
                archive: read_path(row, 1)?,
                member: row.get(2)?,
                ordinal: row.get(3)?,
                stamp: row.get(4)?,
                state: row.get(5)?,
                detail: row.get(6)?,
                source_path: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = hits.len() as i64 > PAGE_SIZE;
    hits.truncate(PAGE_SIZE as usize);
    Ok((hits, more))
}

use crate::{Hit, PAGE_SIZE};
use anyhow::{Result, ensure};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub fn fold(text: &str) -> String {
    text.nfc()
        .case_fold()
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect()
}

#[derive(Default, Clone)]
pub struct SearchScope {
    pub source: Option<i64>,
    pub archive: Option<String>,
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
        |ctx| Ok(fold(&ctx.get::<String>(0)?)),
    )?;
    db.create_scalar_function(
        "scout_basename",
        1,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let path: String = ctx.get(0)?;
            Ok(path.rsplit('/').next().unwrap_or_default().to_owned())
        },
    )?;
    let mut arguments = Vec::<Value>::new();
    let mut bind = |value| {
        arguments.push(value);
        format!("?{}", arguments.len())
    };
    let mut filters = vec!["1".to_owned()];
    if let Some(id) = scope.source {
        filters.push(format!("s.id={}", bind(id.into())));
    }
    if let Some(archive) = &scope.archive {
        filters.push(format!("a.path={}", bind(archive.clone().into())));
    }
    for word in &query.words {
        let needle = bind(word.clone().into());
        let inside = if word.chars().count() >= 3 {
            let phrase = bind(format!("\"{}\"", word.replace('"', "\"\"")).into());
            format!("e.id IN (SELECT rowid FROM entry_search WHERE entry_search MATCH {phrase})")
        } else {
            format!("instr(e.folded, {needle})>0")
        };
        filters.push(format!("({inside} OR e.archive IN (SELECT id FROM archives WHERE instr(scout_fold(path), {needle})>0))"));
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
    let words = bind(query.words.join(" ").into());
    let first = bind(query.words.first().cloned().unwrap_or_default().into());
    let limit = bind((PAGE_SIZE + 1).into());
    let skip = bind(offset.max(0).into());
    let condition = filters.join(" AND ");
    let sql = format!(
        "WITH matches AS (
            SELECT a.path AS archive, e.path AS member, e.ordinal, a.stamp,
                scout_basename(e.folded) AS name,
                CASE WHEN a.error!='' AND s.state!=2 THEN 3 ELSE s.state END AS state,
                CASE WHEN s.state=2 OR a.error='' THEN s.detail ELSE a.error END AS detail,
                row_number() OVER (
                    PARTITION BY a.path, e.ordinal, e.path
                    ORDER BY CASE WHEN a.error!='' THEN 4 WHEN s.state=1 THEN 0
                                  WHEN s.state=3 THEN 1 ELSE 2 END, s.id
                ) AS rank
            FROM entries e JOIN archives a ON e.archive=a.id JOIN sources s ON a.source=s.id
            WHERE {condition}
        )
        SELECT archive, member, ordinal, stamp, state, detail FROM matches WHERE rank=1
        ORDER BY CASE WHEN name={words} THEN 0 WHEN instr(name,{first})=1 THEN 1
                      WHEN instr(name,{first})>0 THEN 2 ELSE 3 END, name, archive, member, ordinal
        LIMIT {limit} OFFSET {skip}"
    );
    let mut statement = db.prepare_cached(&sql)?;
    let mut hits = statement
        .query_map(params_from_iter(arguments), |row| {
            Ok(Hit {
                archive: row.get(0)?,
                member: row.get(1)?,
                ordinal: row.get(2)?,
                stamp: row.get(3)?,
                state: row.get(4)?,
                detail: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = hits.len() as i64 > PAGE_SIZE;
    hits.truncate(PAGE_SIZE as usize);
    Ok((hits, more))
}

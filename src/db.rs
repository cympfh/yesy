use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, params, types::Value};
use serde::Serialize;

#[derive(Debug)]
pub struct Database {
    pub connection: Connection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    pub path: String,
    pub snippet: Option<String>,
    pub size: i64,
    pub created_ns: Option<i64>,
    pub modified_ns: Option<i64>,
}

impl Database {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::new(connection)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    fn new(connection: Connection) -> anyhow::Result<Self> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS documents (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                content TEXT,
                modified_ns INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0,
                created_ns INTEGER
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS documents_fts USING fts5(
                path,
                content,
                content='documents',
                content_rowid='id',
                tokenize='trigram'
            );
            CREATE TRIGGER IF NOT EXISTS documents_insert AFTER INSERT ON documents BEGIN
                INSERT INTO documents_fts(rowid, path, content)
                VALUES (new.id, new.path, new.content);
            END;
            CREATE TRIGGER IF NOT EXISTS documents_delete AFTER DELETE ON documents BEGIN
                INSERT INTO documents_fts(documents_fts, rowid, path, content)
                VALUES ('delete', old.id, old.path, old.content);
            END;
            CREATE TRIGGER IF NOT EXISTS documents_update AFTER UPDATE ON documents BEGIN
                INSERT INTO documents_fts(documents_fts, rowid, path, content)
                VALUES ('delete', old.id, old.path, old.content);
                INSERT INTO documents_fts(rowid, path, content)
                VALUES (new.id, new.path, new.content);
            END;
            ",
        )?;
        let mut statement = connection.prepare("PRAGMA table_info(documents)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        if !columns.iter().any(|column| column == "modified_ns") {
            connection.execute(
                "ALTER TABLE documents ADD COLUMN modified_ns INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "size") {
            connection.execute(
                "ALTER TABLE documents ADD COLUMN size INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "created_ns") {
            connection.execute("ALTER TABLE documents ADD COLUMN created_ns INTEGER", [])?;
        }
        Ok(Self { connection })
    }

    pub fn exists(path: &Path) -> bool {
        path.is_file()
    }

    pub fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<SearchResult>> {
        let parsed = parse_query(query);
        if parsed.include.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 100) as i64;
        let mut results = Vec::new();
        let use_fts = parsed
            .include
            .iter()
            .chain(parsed.exclude.iter())
            .all(|keyword| keyword.chars().count() >= 3);
        if use_fts {
            let fts_query = fts_query(&parsed);
            let mut statement = self.connection.prepare(
                "SELECT d.path, d.content, d.size, d.created_ns, d.modified_ns
                 FROM documents_fts
                 JOIN documents d ON d.id = documents_fts.rowid
                 WHERE documents_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )?;
            let rows = statement.query_map(params![fts_query, limit], |row| {
                Ok(SearchResult {
                    path: row.get(0)?,
                    snippet: row
                        .get::<_, Option<String>>(1)?
                        .as_deref()
                        .map(|text| snippet(text, &parsed.include)),
                    size: row.get(2)?,
                    created_ns: row.get(3)?,
                    modified_ns: row.get(4)?,
                })
            })?;
            for row in rows {
                results.push(row?);
            }
        } else {
            let include_len = parsed.include.len();
            let exclude_len = parsed.exclude.len();
            let include_conditions = (1..=include_len)
                .map(|index| {
                    format!("(path LIKE ?{index} ESCAPE '\\' OR COALESCE(content, '') LIKE ?{index} ESCAPE '\\')")
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let exclude_conditions = ((include_len + 1)..=(include_len + exclude_len))
                .map(|index| {
                    format!(
                        " AND NOT (path LIKE ?{index} ESCAPE '\\' OR COALESCE(content, '') LIKE ?{index} ESCAPE '\\')"
                    )
                })
                .collect::<Vec<_>>()
                .join("");
            let sql = format!(
                "SELECT path, content, size, created_ns, modified_ns FROM documents WHERE {include_conditions}{exclude_conditions} ORDER BY path LIMIT ?{}",
                include_len + exclude_len + 1
            );
            let mut values = parsed
                .include
                .iter()
                .chain(parsed.exclude.iter())
                .map(|keyword| Value::Text(format!("%{}%", escape_like(keyword))))
                .collect::<Vec<_>>();
            values.push(Value::Integer(limit));
            let mut statement = self.connection.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
                Ok(SearchResult {
                    path: row.get(0)?,
                    snippet: row
                        .get::<_, Option<String>>(1)?
                        .as_deref()
                        .map(|text| snippet(text, &parsed.include)),
                    size: row.get(2)?,
                    created_ns: row.get(3)?,
                    modified_ns: row.get(4)?,
                })
            })?;
            for row in rows {
                results.push(row?);
            }
        }
        Ok(results)
    }

    pub fn search_cancellable(
        &self,
        query: &str,
        limit: usize,
        cancelled: Arc<AtomicBool>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.connection
            .progress_handler(100, Some(move || cancelled.load(Ordering::Relaxed)));
        let results = self.search(query, limit);
        self.connection.progress_handler(0, None::<fn() -> bool>);
        results
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedQuery<'a> {
    include: Vec<&'a str>,
    exclude: Vec<&'a str>,
}

fn parse_query(query: &str) -> ParsedQuery<'_> {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for token in query.split_whitespace() {
        if let Some(term) = token.strip_prefix('-') {
            if term.is_empty() {
                continue;
            }
            if term.starts_with('-') {
                include.push(token);
            } else {
                exclude.push(term);
            }
        } else {
            include.push(token);
        }
    }
    ParsedQuery { include, exclude }
}

fn quote_fts_term(keyword: &str) -> String {
    format!("\"{}\"", keyword.replace('"', "\"\""))
}

fn fts_query(parsed: &ParsedQuery<'_>) -> String {
    let mut query = parsed
        .include
        .iter()
        .map(|keyword| quote_fts_term(keyword))
        .collect::<Vec<_>>()
        .join(" AND ");
    for keyword in &parsed.exclude {
        query.push_str(" NOT ");
        query.push_str(&quote_fts_term(keyword));
    }
    query
}

fn escape_like(query: &str) -> String {
    query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn snippet(text: &str, keywords: &[&str]) -> String {
    const CONTEXT_CHARS: usize = 100;
    let lower_text = text.to_lowercase();
    let start = keywords
        .iter()
        .filter_map(|keyword| {
            text.find(keyword).or_else(|| {
                let lower_keyword = keyword.to_lowercase();
                lower_text.find(&lower_keyword).filter(|index| {
                    text.is_char_boundary(*index)
                        && text.is_char_boundary(index + lower_keyword.len())
                })
            })
        })
        .min()
        .unwrap_or(0);
    let before = text[..start].chars().count();
    let snippet_start = text[..start]
        .char_indices()
        .nth(before.saturating_sub(CONTEXT_CHARS))
        .map_or(0, |(index, _)| index);
    let snippet_end = text[start..]
        .char_indices()
        .nth(CONTEXT_CHARS)
        .map_or(text.len(), |(index, _)| start + index);
    let mut result = String::new();
    if snippet_start > 0 {
        result.push('…');
    }
    result.push_str(&text[snippet_start..snippet_end]);
    if snippet_end < text.len() {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_paths_and_contents() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute(
                "INSERT INTO documents(path, content) VALUES ('/tmp/note.txt', 'Rust makes local search possible')",
                [],
            )
            .unwrap();

        assert_eq!(database.search("local search", 100).unwrap().len(), 1);
        assert_eq!(database.search("note.txt", 100).unwrap().len(), 1);
        assert_eq!(database.search("se", 100).unwrap().len(), 1);
        assert!(database.search("missing", 100).unwrap().is_empty());
        assert!(database.search("", 100).unwrap().is_empty());
    }

    #[test]
    fn searches_all_whitespace_separated_keywords() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/both.txt', 'alpha text followed by beta text'),
                    ('/tmp/alpha.txt', 'alpha text only'),
                    ('/tmp/beta.txt', 'beta text only');",
            )
            .unwrap();

        let result = database.search("alpha beta", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/both.txt");
    }

    #[test]
    fn accepts_repeated_ascii_and_full_width_spaces() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute(
                "INSERT INTO documents(path, content) VALUES ('/tmp/note.txt', 'alpha and beta')",
                [],
            )
            .unwrap();

        assert_eq!(
            database
                .search(" alpha  \u{3000} beta ", 100)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn combines_short_keywords_with_and() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/both.txt', 'z rust program'),
                    ('/tmp/one.txt', 'rust program');",
            )
            .unwrap();

        let result = database.search("z rust", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/both.txt");
    }

    #[test]
    fn parses_minus_search_terms() {
        assert_eq!(
            parse_query("foo -bar"),
            ParsedQuery {
                include: vec!["foo"],
                exclude: vec!["bar"],
            }
        );
        assert_eq!(
            parse_query("foo-bar"),
            ParsedQuery {
                include: vec!["foo-bar"],
                exclude: vec![],
            }
        );
        assert_eq!(
            parse_query("foo - bar"),
            ParsedQuery {
                include: vec!["foo", "bar"],
                exclude: vec![],
            }
        );
        assert_eq!(
            parse_query("--flag"),
            ParsedQuery {
                include: vec!["--flag"],
                exclude: vec![],
            }
        );
        assert_eq!(
            parse_query("-bar"),
            ParsedQuery {
                include: vec![],
                exclude: vec!["bar"],
            }
        );
        assert_eq!(
            parse_query("-"),
            ParsedQuery {
                include: vec![],
                exclude: vec![],
            }
        );
        assert_eq!(
            parse_query(" alpha  \u{3000} -beta "),
            ParsedQuery {
                include: vec!["alpha"],
                exclude: vec!["beta"],
            }
        );
    }

    #[test]
    fn excludes_files_matching_minus_terms() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/both.txt', 'alpha text followed by beta text'),
                    ('/tmp/alpha.txt', 'alpha text only'),
                    ('/tmp/beta.txt', 'beta text only');",
            )
            .unwrap();

        let result = database.search("alpha -beta", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/alpha.txt");
        assert!(database.search("-beta", 100).unwrap().is_empty());
        assert_eq!(database.search("alpha -", 100).unwrap().len(), 2);
    }

    #[test]
    fn treats_hyphenated_and_double_dash_terms_as_literals() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/hyphen.txt', 'see foo-bar example'),
                    ('/tmp/flag.txt', 'enable --flag here'),
                    ('/tmp/plain.txt', 'foo and bar only');",
            )
            .unwrap();

        let hyphen = database.search("foo-bar", 100).unwrap();
        assert_eq!(hyphen.len(), 1);
        assert_eq!(hyphen[0].path, "/tmp/hyphen.txt");

        let flag = database.search("--flag", 100).unwrap();
        assert_eq!(flag.len(), 1);
        assert_eq!(flag[0].path, "/tmp/flag.txt");
    }

    #[test]
    fn excludes_short_minus_terms_with_like_search() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/keep.txt', 'rust program'),
                    ('/tmp/drop.txt', 'rust z program');",
            )
            .unwrap();

        let result = database.search("rust -z", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/keep.txt");
    }

    #[test]
    fn excludes_japanese_minus_terms() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/both.txt', '全文検索する'),
                    ('/tmp/keep.txt', 'ファイルを検索する');",
            )
            .unwrap();

        let result = database.search("検索 -全文", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/keep.txt");
    }

    #[test]
    fn keeps_null_content_files_when_exclusion_does_not_match() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/keep.dat', NULL),
                    ('/tmp/binary.dat', NULL),
                    ('/tmp/検索.dat', NULL),
                    ('/tmp/drop-z.dat', NULL),
                    ('/tmp/keep-beta.dat', NULL);",
            )
            .unwrap();

        let like = database.search("keep -z", 100).unwrap();
        assert_eq!(
            like.iter()
                .map(|result| result.path.as_str())
                .collect::<Vec<_>>(),
            ["/tmp/keep-beta.dat", "/tmp/keep.dat"]
        );

        let like_short = database.search("bi -beta", 100).unwrap();
        assert_eq!(
            like_short
                .iter()
                .map(|result| result.path.as_str())
                .collect::<Vec<_>>(),
            ["/tmp/binary.dat"]
        );

        let like_japanese = database.search("検索 -文章", 100).unwrap();
        assert_eq!(like_japanese.len(), 1);
        assert_eq!(like_japanese[0].path, "/tmp/検索.dat");

        let fts = database.search("keep -beta", 100).unwrap();
        assert_eq!(fts.len(), 1);
        assert_eq!(fts[0].path, "/tmp/keep.dat");
    }

    #[test]
    fn excludes_when_the_minus_term_is_only_in_the_path() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/beta-notes.txt', 'alpha text only'),
                    ('/tmp/notes.txt', 'alpha text only');",
            )
            .unwrap();

        let result = database.search("alpha -beta", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/notes.txt");
    }

    #[test]
    fn excludes_every_minus_term() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/alpha.txt', 'alpha text only'),
                    ('/tmp/alpha-beta.txt', 'alpha and beta'),
                    ('/tmp/alpha-gamma.txt', 'alpha and gamma'),
                    ('/tmp/all.txt', 'alpha beta gamma');",
            )
            .unwrap();

        let result = database.search("alpha -beta -gamma", 100).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, "/tmp/alpha.txt");
    }

    #[test]
    fn applies_limit_after_exclusions() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute_batch(
                "INSERT INTO documents(path, content) VALUES
                    ('/tmp/a1.txt', 'alpha text'),
                    ('/tmp/a2.txt', 'alpha text'),
                    ('/tmp/a3.txt', 'alpha text'),
                    ('/tmp/b1.txt', 'alpha beta'),
                    ('/tmp/b2.txt', 'alpha beta');",
            )
            .unwrap();

        let all = database.search("alpha -beta", 100).unwrap();
        let mut all_paths = all
            .iter()
            .map(|result| result.path.as_str())
            .collect::<Vec<_>>();
        all_paths.sort();
        assert_eq!(all_paths, ["/tmp/a1.txt", "/tmp/a2.txt", "/tmp/a3.txt"]);

        let limited = database.search("alpha -beta", 2).unwrap();
        assert_eq!(limited.len(), 2);
        assert!(
            limited
                .iter()
                .all(|result| all_paths.contains(&result.path.as_str()))
        );
    }

    #[test]
    fn searches_japanese_text() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute(
                "INSERT INTO documents(path, content) VALUES ('/tmp/メモ.txt', 'ローカルファイルを全文検索する')",
                [],
            )
            .unwrap();

        assert_eq!(database.search("全文検索", 100).unwrap().len(), 1);
        assert_eq!(database.search("検索", 100).unwrap().len(), 1);
        assert_eq!(database.search("メモ", 100).unwrap().len(), 1);
    }

    #[test]
    fn cancels_search_and_reuses_the_connection() {
        let database = Database::open_in_memory().unwrap();
        database
            .connection
            .execute(
                "WITH RECURSIVE numbers(n) AS (\
                    VALUES(1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 1000\
                 ) \
                 INSERT INTO documents(path, content) \
                 SELECT printf('/tmp/%d.txt', n), 'find this text' FROM numbers",
                [],
            )
            .unwrap();

        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(database.search_cancellable("fi", 100, cancelled).is_err());
        assert!(!database.search("find", 100).unwrap().is_empty());
    }

    #[test]
    fn makes_bounded_snippets() {
        let text = format!("{}needle{}", "a".repeat(200), "b".repeat(200));
        let snippet = snippet(&text, &["needle"]);
        assert!(snippet.contains("needle"));
        assert!(snippet.chars().count() <= 202);
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
    }
}

//! Collection indexes. PocketBase stores them as `CREATE INDEX` statements; slonbase accepts
//! the same strings but only a safe subset:
//!
//! ```text
//! CREATE [UNIQUE] INDEX name ON table [USING method] (item, ...) [INCLUDE (column, ...)]
//!     [WHERE condition]
//! item: column | lower(column) | (column->>'key') | JSON_EXTRACT(column, '$.key.key')
//!       followed by [COLLATE NOCASE] [operator class] [ASC|DESC]
//!     | fts('language', column, ...)
//! ```
//!
//! The method is one of [`METHODS`] and the operator class one of [`OPERATOR_CLASSES`]. A
//! condition compares columns with literals (`=`, `!=`, `<`, ..., `IS [NOT] NULL`, combined
//! with `AND`, `OR`, `NOT` and parentheses), like the ones PocketBase makes for auth
//! collections. The SQL that runs is always regenerated from the parsed form with quoted
//! identifiers.
//!
//! `fts()` is a full-text index over text columns, the only item of its `gin` index, which
//! has no condition; the `fts()` filter function searches it.
//!
//! An expression is written as filters compile to, so that they use the index: `lower(column)`
//! for `field:lower` (and `COLLATE NOCASE`), `column #>> '{"key"}'` for a JSON path.

use super::model::{Collection, FieldKind};
use crate::filter::{json_key, json_text, quote_ident};

/// The index methods (`USING`); the first is the default.
pub const METHODS: [&str; 7] = ["btree", "gin", "gist", "brin", "hash", "hnsw", "ivfflat"];

/// The operator classes an index item can name. The `trgm` ones come with the `pg_trgm`
/// extension.
pub const OPERATOR_CLASSES: [&str; 8] = [
    "jsonb_ops",
    "jsonb_path_ops",
    "gin_trgm_ops",
    "gist_trgm_ops",
    "text_pattern_ops",
    "vector_cosine_ops",
    "vector_l2_ops",
    "vector_ip_ops",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    /// One of [`METHODS`].
    pub method: &'static str,
    pub columns: Vec<IndexColumn>,
    /// Columns stored in the index without being part of its key.
    pub include: Vec<String>,
    /// The condition of a partial index.
    pub predicate: Option<Vec<Pred>>,
}

/// One item of an index's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumn {
    /// The column the item reads.
    pub name: String,
    pub expression: Expression,
    /// `COLLATE NOCASE`: indexed as `lower(column)`.
    pub nocase: bool,
    /// One of [`OPERATOR_CLASSES`].
    pub class: Option<&'static str>,
    pub desc: bool,
    /// The column is a date that can be empty (which the field's type says, see
    /// [`Index::of`]): its `NULL`s are kept where sorts have them, below every date.
    empty_first: bool,
}

/// What an index item computes from its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expression {
    /// The column itself.
    Column,
    /// `lower(column)`.
    Lower,
    /// The text at a path of a JSON column.
    Json(Vec<String>),
    /// The point of a `geoPoint` column. Written as the column alone, which the field's type
    /// turns into this.
    Point,
    /// The words of the column and of `rest`, as `language` reduces them.
    Search { language: String, rest: Vec<String> },
}

/// Most columns one full-text index covers.
const MAX_SEARCH_COLUMNS: usize = 8;

/// The `tsvector` of a full-text index over `columns` (quoted), as it is indexed and as it
/// is searched. In a ranking, words of the first four columns weigh `A` to `D`, and those of
/// the rest `D`.
pub fn search_vector(language: &str, columns: &[String]) -> String {
    let parts: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let weight = ["A", "B", "C", "D"][i.min(3)];
            format!(
                "setweight(to_tsvector('{language}'::regconfig, coalesce({column}, '')), '{weight}')"
            )
        })
        .collect();
    parts.join(" || ")
}

/// A token of a partial index's condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pred {
    Column(String),
    /// A string literal (unquoted).
    Text(String),
    /// A number, `TRUE`, `FALSE` or `NULL`, as written (validated).
    Literal(String),
    /// `=`, `!=`, `<`, `<=`, `>`, `>=`.
    Op(&'static str),
    /// `AND`, `OR`, `NOT`, `IS`, `(`, `)`.
    Word(&'static str),
}

impl Index {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let tokens = tokenize(raw)?;

        // simple recursive-descent over the token list
        let mut pos = 0;
        let next = |pos: &mut usize| -> Option<&str> {
            let w = tokens.get(*pos).map(String::as_str);
            *pos += 1;
            w
        };
        let is = |w: Option<&str>, word: &str| w.is_some_and(|w| w.eq_ignore_ascii_case(word));

        if !is(next(&mut pos), "CREATE") {
            return Err("expected CREATE".into());
        }
        let mut unique = false;
        let mut word = next(&mut pos);
        if is(word, "UNIQUE") {
            unique = true;
            word = next(&mut pos);
        }
        if !is(word, "INDEX") {
            return Err("expected INDEX".into());
        }
        let mut word = next(&mut pos);
        if is(word, "IF") {
            if !is(next(&mut pos), "NOT") || !is(next(&mut pos), "EXISTS") {
                return Err("expected IF NOT EXISTS".into());
            }
            word = next(&mut pos);
        }
        let name = identifier(word).ok_or("invalid index name")?;
        if !is(next(&mut pos), "ON") {
            return Err("expected ON".into());
        }
        // the table name is validated by the caller against the collection name
        identifier(next(&mut pos)).ok_or("invalid table name")?;
        let mut word = next(&mut pos);
        let mut method = METHODS[0];
        if is(word, "USING") {
            let name = next(&mut pos).unwrap_or_default();
            method = one_of(&METHODS, name)
                .ok_or_else(|| format!("the index method must be one of {}", METHODS.join(", ")))?;
            word = next(&mut pos);
        }
        if word != Some("(") {
            return Err("expected a column list".into());
        }

        let mut columns = Vec::new();
        loop {
            columns.push(parse_column(&tokens, &mut pos)?);
            match tokens.get(pos).map(String::as_str) {
                Some(",") => pos += 1,
                Some(")") => break,
                _ => return Err("unexpected text in the column list".into()),
            }
        }
        pos += 1;

        let next = |pos: &mut usize| -> Option<&str> {
            let w = tokens.get(*pos).map(String::as_str);
            *pos += 1;
            w
        };
        let mut word = next(&mut pos);
        let mut include = Vec::new();
        if is(word, "INCLUDE") {
            if next(&mut pos) != Some("(") {
                return Err("expected the INCLUDE columns".into());
            }
            loop {
                include.push(identifier(next(&mut pos)).ok_or("invalid column name")?);
                match next(&mut pos) {
                    Some(",") => continue,
                    Some(")") => break,
                    _ => return Err("unexpected text in INCLUDE".into()),
                }
            }
            word = next(&mut pos);
        }
        let predicate = match word {
            None => None,
            Some(";") if pos >= tokens.len() => None,
            Some(w) if w.eq_ignore_ascii_case("WHERE") => {
                Some(parse_predicate(where_clause(raw)?)?)
            }
            _ => return Err("unexpected text after the column list".into()),
        };

        let search = columns
            .iter()
            .any(|c| matches!(c.expression, Expression::Search { .. }));
        if search && (method != "gin" || columns.len() > 1) {
            return Err("fts() must be the only item of a USING gin index".into());
        }
        // (a search doesn't repeat the condition, so it couldn't use the index)
        if search && predicate.is_some() {
            return Err("an fts() index can't have a WHERE condition".into());
        }
        if unique && method != "btree" {
            return Err("only btree indexes can be unique".into());
        }
        if method != "btree" && columns.iter().any(|c| c.desc) {
            return Err("only btree indexes can be sorted descending".into());
        }

        Ok(Self {
            name,
            unique,
            method,
            columns,
            include,
            predicate,
        })
    }

    /// The item of a unique index on exactly the column `field` (in any case), other than a
    /// JSON path: what makes a field an identity field.
    pub fn unique_on(&self, field: &str) -> Option<&IndexColumn> {
        match self.columns.as_slice() {
            [only]
                if self.unique
                    && only.name.eq_ignore_ascii_case(field)
                    && !matches!(only.expression, Expression::Json(_)) =>
            {
                Some(only)
            }
            _ => None,
        }
    }

    /// Whether the index holds every row with a non-empty `column`: it has no condition, or
    /// only `column != ''`.
    pub fn covers_non_empty(&self, column: &str) -> bool {
        let Some(predicate) = &self.predicate else {
            return true;
        };
        let named = |c: &String| c.eq_ignore_ascii_case(column);
        let empty = |t: &String| t.is_empty();
        matches!(predicate.as_slice(),
            [Pred::Column(c), Pred::Op("<>"), Pred::Text(t)]
            | [Pred::Text(t), Pred::Op("<>"), Pred::Column(c)] if named(c) && empty(t))
    }

    /// The table name used in the raw statement.
    pub fn table_of(raw: &str) -> Option<String> {
        let tokens = tokenize(raw).ok()?;
        let on = tokens.iter().position(|t| t.eq_ignore_ascii_case("ON"))?;
        identifier(tokens.get(on + 1).map(String::as_str))
    }

    /// An index of `c`, with what its columns' field types say about them.
    pub fn of(c: &Collection, raw: &str) -> Option<Self> {
        let mut index = Self::parse(raw).ok()?;
        if index.method == "gist" {
            for column in &mut index.columns {
                if column.expression == Expression::Column
                    && c.field(&column.name)
                        .is_some_and(|f| matches!(f.kind, FieldKind::GeoPoint(_)))
                {
                    column.expression = Expression::Point;
                }
            }
        }
        if index.method == "btree" {
            for column in &mut index.columns {
                if column.expression == Expression::Column {
                    column.empty_first = c
                        .field(&column.name)
                        .is_some_and(|f| c.sorts_empty_first(f));
                }
            }
        }
        Some(index)
    }

    /// The canonical PocketBase-style statement stored in the collection.
    pub fn to_pocketbase_sql(&self, table: &str) -> String {
        let quote = |c: &str| format!("`{c}`");
        let columns: Vec<String> = self
            .columns
            .iter()
            .map(|c| {
                let name = quote(&c.name);
                let item = match &c.expression {
                    Expression::Column | Expression::Point => name,
                    Expression::Lower => format!("lower({name})"),
                    Expression::Json(path) => match path.as_slice() {
                        [key] => format!("({name}->>'{key}')"),
                        keys => format!("JSON_EXTRACT({name}, '$.{}')", keys.join(".")),
                    },
                    Expression::Search { language, rest } => {
                        let rest: String = rest.iter().map(|c| format!(", {}", quote(c))).collect();
                        format!("fts('{language}', {name}{rest})")
                    }
                };
                let nocase = if c.nocase { " COLLATE NOCASE" } else { "" };
                format!("{item}{nocase}{}", c.options())
            })
            .collect();
        format!(
            "CREATE {}INDEX `{}` ON `{}` {}({}){}{}",
            if self.unique { "UNIQUE " } else { "" },
            self.name,
            table,
            self.using(),
            columns.join(", "),
            self.include_sql(quote),
            self.where_sql(quote)
        )
    }

    fn using(&self) -> String {
        match self.method {
            "btree" => String::new(),
            method => format!("USING {method} "),
        }
    }

    fn include_sql(&self, quote: impl Fn(&str) -> String) -> String {
        if self.include.is_empty() {
            return String::new();
        }
        let columns: Vec<String> = self.include.iter().map(|c| quote(c)).collect();
        format!(" INCLUDE ({})", columns.join(", "))
    }

    /// ` WHERE ...` for a partial index (empty otherwise), with columns quoted by `quote`.
    fn where_sql(&self, quote: impl Fn(&str) -> String) -> String {
        let Some(predicate) = &self.predicate else {
            return String::new();
        };
        let parts: Vec<String> = predicate
            .iter()
            .map(|p| match p {
                Pred::Column(c) => quote(c),
                Pred::Text(t) => format!("'{}'", t.replace('\'', "''")),
                Pred::Literal(l) => l.clone(),
                Pred::Op(o) => (*o).to_string(),
                Pred::Word(w) => (*w).to_string(),
            })
            .collect();
        format!(" WHERE {}", parts.join(" "))
    }

    /// The columns the index reads: in its key, in `INCLUDE` and in its condition.
    pub fn fields(&self) -> impl Iterator<Item = &str> {
        let predicate = self
            .predicate
            .iter()
            .flatten()
            .filter_map(|token| match token {
                Pred::Column(name) => Some(name.as_str()),
                _ => None,
            });
        // (an fts() item reads its other columns too)
        let searched = self.columns.iter().flat_map(|c| match &c.expression {
            Expression::Search { rest, .. } => rest.as_slice(),
            _ => &[],
        });
        self.columns
            .iter()
            .map(|c| c.name.as_str())
            .chain(searched.map(String::as_str))
            .chain(self.include.iter().map(String::as_str))
            .chain(predicate)
    }

    /// The PostgreSQL statement.
    pub fn to_postgres_sql(&self, table_ref: &str) -> String {
        let columns: Vec<String> = self
            .columns
            .iter()
            .map(|c| {
                let name = quote_ident(&c.name);
                let item = match &c.expression {
                    Expression::Column if c.nocase => format!("lower({name})"),
                    Expression::Column => name,
                    Expression::Lower => format!("lower({name})"),
                    Expression::Point => format!("({})", crate::geo::point_sql(&name)),
                    // written as filters compile to (the keys passed `json_key` when parsed)
                    Expression::Json(path) if c.nocase => {
                        format!("lower({})", json_text(&name, path))
                    }
                    Expression::Json(path) => json_text(&name, path),
                    Expression::Search { language, rest } => {
                        let columns: Vec<String> = std::iter::once(name)
                            .chain(rest.iter().map(|c| quote_ident(c)))
                            .collect();
                        format!("({})", search_vector(language, &columns))
                    }
                };
                // (PostgreSQL's own order puts `NULL` above every value)
                let nulls = match (c.empty_first, c.desc) {
                    (false, _) => "",
                    (true, false) => " NULLS FIRST",
                    (true, true) => " NULLS LAST",
                };
                format!("{item}{}{nulls}", c.options())
            })
            .collect();
        format!(
            "CREATE {}INDEX {} ON {} {}({}){}{}",
            if self.unique { "UNIQUE " } else { "" },
            quote_ident(&self.name),
            table_ref,
            self.using(),
            columns.join(", "),
            self.include_sql(quote_ident),
            self.where_sql(quote_ident)
        )
    }
}

impl IndexColumn {
    /// The operator class and order, as they follow the item in both dialects.
    fn options(&self) -> String {
        let class = self.class.map(|c| format!(" {c}")).unwrap_or_default();
        format!("{class}{}", if self.desc { " DESC" } else { "" })
    }
}

/// The word of `list` that `word` is, in any case.
fn one_of(list: &[&'static str], word: &str) -> Option<&'static str> {
    list.iter().find(|w| w.eq_ignore_ascii_case(word)).copied()
}

/// One item of the column list, starting at `pos`.
fn parse_column(tokens: &[String], pos: &mut usize) -> Result<IndexColumn, String> {
    let at = |i: usize| tokens.get(i).map(String::as_str);
    let is = |i: usize, word: &str| at(i).is_some_and(|w| w.eq_ignore_ascii_case(word));
    let column = |i: usize| identifier(at(i)).ok_or("invalid column name");
    let string = |i: usize| at(i)?.strip_prefix('\'')?.strip_suffix('\'');
    let expect = |i: usize, word: &str| {
        if at(i) == Some(word) {
            Ok(())
        } else {
            Err(format!("expected {word:?}"))
        }
    };
    // the keys of `$.a.b`
    let keys = |path: &str| -> Result<Vec<String>, String> {
        let keys: Vec<String> = path.split('.').map(str::to_string).collect();
        if keys.iter().all(|k| json_key(k)) {
            Ok(keys)
        } else {
            Err("invalid JSON path".into())
        }
    };
    // `column ->> 'key'`, with `i` at the column
    let json = |i: usize| -> Result<(String, Expression), String> {
        let name = column(i)?;
        expect(i + 1, "->>")?;
        let key = string(i + 2).ok_or("expected a quoted JSON key")?;
        // one key: `->>'a,b'` reads the key `a,b`, not a path
        if !json_key(key) {
            return Err("invalid JSON path".into());
        }
        Ok((name, Expression::Json(vec![key.to_string()])))
    };

    let mut i = *pos;
    if is(i, "fts") && at(i + 1) == Some("(") {
        // (a configuration's name, which is written into the SQL)
        let language = string(i + 2)
            .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .ok_or("fts() takes a language first, like fts('english', title)")?
            .to_ascii_lowercase();
        let mut columns: Vec<String> = Vec::new();
        i += 3;
        while at(i) == Some(",") {
            let next = column(i + 1)?;
            if columns.iter().any(|c| c.eq_ignore_ascii_case(&next)) {
                return Err(format!("fts() names {next:?} twice"));
            }
            columns.push(next);
            i += 2;
        }
        expect(i, ")")?;
        if columns.is_empty() || columns.len() > MAX_SEARCH_COLUMNS {
            return Err(format!("fts() takes 1 to {MAX_SEARCH_COLUMNS} columns"));
        }
        *pos = i + 1;
        let name = columns.remove(0);
        return Ok(IndexColumn {
            name,
            expression: Expression::Search {
                language,
                rest: columns,
            },
            nocase: false,
            class: None,
            desc: false,
            empty_first: false,
        });
    }
    let (name, expression) = if is(i, "lower") && at(i + 1) == Some("(") {
        let name = column(i + 2)?;
        expect(i + 3, ")")?;
        i += 4;
        (name, Expression::Lower)
    } else if is(i, "JSON_EXTRACT") && at(i + 1) == Some("(") {
        let name = column(i + 2)?;
        expect(i + 3, ",")?;
        let path = string(i + 4)
            .and_then(|p| p.strip_prefix("$."))
            .ok_or("expected a JSON path like '$.key'")?;
        let path = keys(path)?;
        expect(i + 5, ")")?;
        i += 6;
        (name, Expression::Json(path))
    } else if at(i) == Some("(") {
        let found = json(i + 1)?;
        expect(i + 4, ")")?;
        i += 5;
        found
    } else if at(i + 1) == Some("->>") {
        let found = json(i)?;
        i += 3;
        found
    } else {
        let name = column(i)?;
        if at(i + 1) == Some("(") {
            return Err("only lower() and JSON paths can be indexed".into());
        }
        i += 1;
        (name, Expression::Column)
    };

    let mut nocase = false;
    if is(i, "COLLATE") {
        if !is(i + 1, "NOCASE") {
            return Err("only COLLATE NOCASE is supported in indexes".into());
        }
        nocase = true;
        i += 2;
    }
    let class = at(i).and_then(|w| one_of(&OPERATOR_CLASSES, w));
    if class.is_some() {
        i += 1;
    }
    let mut desc = false;
    if is(i, "ASC") {
        i += 1;
    } else if is(i, "DESC") {
        desc = true;
        i += 1;
    }
    *pos = i;
    Ok(IndexColumn {
        name,
        expression,
        nocase,
        class,
        desc,
        empty_first: false,
    })
}

/// The text after the `WHERE` of an index statement (outside quoted identifiers).
fn where_clause(raw: &str) -> Result<&str, String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'`' | b'[' | b'\'' => {
                let close = match bytes[i] {
                    b'[' => b']',
                    c => c,
                };
                i += 1;
                while i < bytes.len() && bytes[i] != close {
                    i += 1;
                }
                i += 1;
            }
            _ => {
                let boundary = |j: usize| {
                    j >= bytes.len() || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                };
                // (bytes: `i` can be inside a multi-byte character; a match is ASCII, so the
                // slice after it is on a character boundary)
                if bytes[i..].len() >= 5
                    && bytes[i..i + 5].eq_ignore_ascii_case(b"WHERE")
                    && (i == 0 || boundary(i - 1))
                    && boundary(i + 5)
                {
                    return Ok(raw[i + 5..].trim().trim_end_matches(';').trim());
                }
                i += 1;
            }
        }
    }
    Err("expected WHERE".into())
}

/// Longest condition of a partial index (in tokens).
const MAX_PREDICATE_TOKENS: usize = 64;

/// Parses and checks a partial index's condition: comparisons of columns with literals.
fn parse_predicate(text: &str) -> Result<Vec<Pred>, String> {
    let invalid = || "only comparisons of columns with literals are supported in WHERE".to_string();
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let token = match c {
            '(' => {
                i += 1;
                Pred::Word("(")
            }
            ')' => {
                i += 1;
                Pred::Word(")")
            }
            '\'' => {
                let mut value = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err("unterminated string in WHERE".into()),
                        Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                            value.push('\'');
                            i += 2;
                        }
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(ch) => {
                            value.push(*ch);
                            i += 1;
                        }
                    }
                }
                Pred::Text(value)
            }
            '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                let start = i;
                i += 1;
                while i < chars.len() && chars[i] != close {
                    i += 1;
                }
                i += 1;
                let quoted: String = chars[start..i.min(chars.len())].iter().collect();
                Pred::Column(identifier(Some(&quoted)).ok_or_else(invalid)?)
            }
            '=' | '!' | '<' | '>' => {
                let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
                let (op, len) = match two.as_str() {
                    "==" => ("=", 2),
                    "!=" | "<>" => ("<>", 2),
                    "<=" => ("<=", 2),
                    ">=" => (">=", 2),
                    _ => match c {
                        '=' => ("=", 1),
                        '<' => ("<", 1),
                        '>' => (">", 1),
                        _ => return Err(invalid()),
                    },
                };
                i += len;
                Pred::Op(op)
            }
            _ => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | '.' | '-'))
                {
                    i += 1;
                }
                if start == i {
                    return Err(invalid());
                }
                let word: String = chars[start..i].iter().collect();
                let upper = word.to_ascii_uppercase();
                match upper.as_str() {
                    "AND" => Pred::Word("AND"),
                    "OR" => Pred::Word("OR"),
                    "NOT" => Pred::Word("NOT"),
                    "IS" => Pred::Word("IS"),
                    "NULL" | "TRUE" | "FALSE" => Pred::Literal(upper),
                    _ if word.parse::<f64>().is_ok_and(f64::is_finite) => Pred::Literal(word),
                    _ => Pred::Column(identifier(Some(&word)).ok_or_else(invalid)?),
                }
            }
        };
        out.push(token);
        if out.len() > MAX_PREDICATE_TOKENS {
            return Err("the WHERE condition is too long".into());
        }
    }
    check_predicate(&out).then_some(out).ok_or_else(invalid)
}

/// Whether the tokens form `cond ((AND|OR) cond)*`, where cond is `NOT cond`, `( ... )`,
/// `operand op operand` or `operand IS [NOT] NULL`.
fn check_predicate(tokens: &[Pred]) -> bool {
    fn operand(t: Option<&Pred>) -> bool {
        matches!(t, Some(Pred::Column(_) | Pred::Text(_) | Pred::Literal(_)))
    }
    fn cond(t: &[Pred], pos: &mut usize, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match t.get(*pos) {
            Some(Pred::Word("NOT")) => {
                *pos += 1;
                cond(t, pos, depth + 1)
            }
            Some(Pred::Word("(")) => {
                *pos += 1;
                if !expr(t, pos, depth + 1) || t.get(*pos) != Some(&Pred::Word(")")) {
                    return false;
                }
                *pos += 1;
                true
            }
            _ => {
                if !operand(t.get(*pos)) {
                    return false;
                }
                *pos += 1;
                match t.get(*pos) {
                    Some(Pred::Op(_)) => {
                        *pos += 1;
                        let ok = operand(t.get(*pos));
                        *pos += 1;
                        ok
                    }
                    Some(Pred::Word("IS")) => {
                        *pos += 1;
                        if t.get(*pos) == Some(&Pred::Word("NOT")) {
                            *pos += 1;
                        }
                        let ok = t.get(*pos) == Some(&Pred::Literal("NULL".into()));
                        *pos += 1;
                        ok
                    }
                    _ => false,
                }
            }
        }
    }
    fn expr(t: &[Pred], pos: &mut usize, depth: usize) -> bool {
        if !cond(t, pos, depth) {
            return false;
        }
        while matches!(t.get(*pos), Some(Pred::Word("AND" | "OR"))) {
            *pos += 1;
            if !cond(t, pos, depth) {
                return false;
            }
        }
        true
    }
    let mut pos = 0;
    !tokens.is_empty() && expr(tokens, &mut pos, 0) && pos == tokens.len()
}

/// An identifier token, unquoted from `"x"`, `` `x` `` or `[x]`. Only `[A-Za-z0-9_]` allowed.
fn identifier(token: Option<&str>) -> Option<String> {
    let token = token?;
    let inner = ["\"", "`", "["]
        .iter()
        .zip(["\"", "`", "]"])
        .find_map(|(open, close)| token.strip_prefix(open).and_then(|t| t.strip_suffix(close)))
        .unwrap_or(token);
    let valid = !inner.is_empty()
        && inner.len() <= 63
        && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| inner.to_string())
}

fn tokenize(raw: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '(' | ')' | ',' | ';' => {
                tokens.push(c.to_string());
                i += 1;
            }
            '"' | '`' | '[' | '\'' => {
                let close = if c == '[' { ']' } else { c };
                let start = i;
                i += 1;
                while i < chars.len() && chars[i] != close {
                    i += 1;
                }
                if i >= chars.len() {
                    return Err("unterminated quoted identifier or string".into());
                }
                i += 1;
                tokens.push(chars[start..i].iter().collect());
            }
            '-' if chars[i..].starts_with(&['-', '>', '>']) => {
                tokens.push("->>".into());
                i += 3;
            }
            _ => {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '(' | ')' | ',' | ';' | '"' | '`' | '[' | '\'')
                    && !chars[i..].starts_with(&['-', '>', '>'])
                {
                    i += 1;
                }
                tokens.push(chars[start..i].iter().collect());
            }
        }
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_ascii_spaces_dont_break_a_partial_index() {
        // (U+00A0 and U+3000 are whitespace, and more than one byte long)
        for raw in [
            "CREATE\u{a0}INDEX idx ON posts (title) WHERE title != ''",
            "CREATE INDEX idx ON posts (title)\u{a0}WHERE\u{3000}title != ''",
            "CREATE INDEX idx ON posts (title) WHERE title != 'é'",
        ] {
            let idx = Index::parse(raw).unwrap_or_else(|err| panic!("{raw:?}: {err}"));
            assert!(idx.predicate.is_some(), "{raw:?}");
        }
    }

    #[test]
    fn parses_pocketbase_indexes() {
        let idx = Index::parse("CREATE UNIQUE INDEX `idx_title` ON `posts` (`title`)").unwrap();
        assert_eq!(
            idx,
            Index {
                name: "idx_title".into(),
                unique: true,
                method: "btree",
                columns: vec![plain("title", false)],
                include: vec![],
                predicate: None,
            }
        );

        let idx = Index::parse(
            "create index if not exists \"idx_multi\" on posts (status, \"created\" DESC);",
        )
        .unwrap();
        assert!(!idx.unique);
        assert_eq!(
            idx.columns,
            vec![plain("status", false), plain("created", true)]
        );
        assert_eq!(
            Index::table_of("CREATE INDEX x ON [posts] (a)").as_deref(),
            Some("posts")
        );

        assert_eq!(
            idx.to_pocketbase_sql("posts"),
            "CREATE INDEX `idx_multi` ON `posts` (`status`, `created` DESC)"
        );
        assert_eq!(
            idx.to_postgres_sql("slonbase.\"posts\""),
            "CREATE INDEX \"idx_multi\" ON slonbase.\"posts\" (\"status\", \"created\" DESC)"
        );
    }

    #[test]
    fn rejects_unsupported_or_unsafe_indexes() {
        for raw in [
            "",
            "DROP TABLE posts",
            "CREATE INDEX idx ON posts",
            "CREATE INDEX idx ON posts ()",
            "CREATE INDEX idx ON posts (upper(title))",
            "CREATE INDEX idx ON posts (lower(title || 'x'))",
            "CREATE INDEX idx ON posts (title COLLATE binary)",
            "CREATE INDEX idx ON posts (title no_such_ops)",
            "CREATE INDEX idx ON posts USING rum (title)",
            "CREATE UNIQUE INDEX idx ON posts USING gin (title)",
            "CREATE INDEX idx ON posts USING brin (title DESC)",
            "CREATE INDEX idx ON posts (meta->>'a''b')",
            "CREATE INDEX idx ON posts (meta->>'a}')",
            "CREATE INDEX idx ON posts (meta->>'a,b')",
            "CREATE INDEX idx ON posts (meta->>'a.b')",
            "CREATE INDEX idx ON posts (meta->'a')",
            "CREATE INDEX idx ON posts (JSON_EXTRACT(meta, 'a'))",
            "CREATE INDEX idx ON posts (title) INCLUDE ()",
            "CREATE INDEX idx ON posts (title) WHERE lower(title) != ''",
            "CREATE INDEX idx ON posts (title) WHERE title != ''; DROP TABLE posts",
            "CREATE INDEX idx ON posts (title) WHERE title IN (SELECT 1)",
            "CREATE INDEX idx ON posts (title) WHERE title",
            "CREATE INDEX idx ON posts (title) WHERE title = 'x",
            "CREATE INDEX idx ON posts (title) WHERE (title = 'x'",
            "CREATE INDEX idx ON posts (title) WHERE",
            "CREATE INDEX idx ON posts (title); DROP TABLE posts",
            "CREATE INDEX \"bad name\" ON posts (title)",
            "CREATE INDEX idx ON posts (\"a\"\"b\")",
            "CREATE INDEX `unterminated ON posts (title)",
        ] {
            assert!(Index::parse(raw).is_err(), "{raw:?} should be rejected");
        }
    }

    fn plain(name: &str, desc: bool) -> IndexColumn {
        IndexColumn {
            name: name.into(),
            expression: Expression::Column,
            nocase: false,
            class: None,
            desc,
            empty_first: false,
        }
    }

    #[test]
    fn methods_classes_and_expressions() {
        // (what is written, what is kept, what PostgreSQL runs after `ON t `)
        for (raw, kept, sql) in [
            (
                "CREATE INDEX i ON posts using GIN (tags jsonb_path_ops)",
                "CREATE INDEX `i` ON `posts` USING gin (`tags` jsonb_path_ops)",
                "USING gin (\"tags\" jsonb_path_ops)",
            ),
            (
                "CREATE INDEX i ON posts USING gin (title GIN_TRGM_OPS)",
                "CREATE INDEX `i` ON `posts` USING gin (`title` gin_trgm_ops)",
                "USING gin (\"title\" gin_trgm_ops)",
            ),
            (
                "CREATE INDEX i ON posts USING btree (lower(title) DESC)",
                "CREATE INDEX `i` ON `posts` (lower(`title`) DESC)",
                "(lower(\"title\") DESC)",
            ),
            (
                "CREATE UNIQUE INDEX i ON posts (title collate nocase)",
                "CREATE UNIQUE INDEX `i` ON `posts` (`title` COLLATE NOCASE)",
                "(lower(\"title\"))",
            ),
            (
                "CREATE INDEX i ON posts (meta->>'sku', status)",
                "CREATE INDEX `i` ON `posts` ((`meta`->>'sku'), `status`)",
                "((\"meta\" #>> '{\"sku\"}'::text[]), \"status\")",
            ),
            (
                "CREATE INDEX i ON posts (JSON_EXTRACT(\"meta\", '$.a.b'))",
                "CREATE INDEX `i` ON `posts` (JSON_EXTRACT(`meta`, '$.a.b'))",
                "((\"meta\" #>> '{\"a\",\"b\"}'::text[]))",
            ),
            (
                "CREATE UNIQUE INDEX i ON posts (meta->>'null')",
                "CREATE UNIQUE INDEX `i` ON `posts` ((`meta`->>'null'))",
                "((\"meta\" #>> '{\"null\"}'::text[]))",
            ),
            (
                "CREATE INDEX i ON posts (status) INCLUDE (title) WHERE status != ''",
                "CREATE INDEX `i` ON `posts` (`status`) INCLUDE (`title`) WHERE `status` <> ''",
                "(\"status\") INCLUDE (\"title\") WHERE \"status\" <> ''",
            ),
            (
                "CREATE INDEX i ON posts USING brin (created)",
                "CREATE INDEX `i` ON `posts` USING brin (`created`)",
                "USING brin (\"created\")",
            ),
        ] {
            let idx = Index::parse(raw).unwrap_or_else(|err| panic!("{raw:?}: {err}"));
            assert_eq!(idx.to_pocketbase_sql("posts"), kept, "{raw:?}");
            assert_eq!(Index::parse(kept).unwrap(), idx, "{raw:?}: round trip");
            let ran = idx.to_postgres_sql("t");
            assert_eq!(ran.split_once(" ON t ").unwrap().1, sql, "{raw:?}");
        }
    }

    #[test]
    fn partial_indexes() {
        // what PocketBase makes for auth collections
        let idx = Index::parse(
            "CREATE UNIQUE INDEX `idx_email_pbc_1` ON `users` (`email`) WHERE `email` != ''",
        )
        .unwrap();
        assert!(idx.unique);
        assert_eq!(
            idx.to_postgres_sql("slonbase.\"users\""),
            "CREATE UNIQUE INDEX \"idx_email_pbc_1\" ON slonbase.\"users\" (\"email\") WHERE \"email\" <> ''"
        );
        assert_eq!(
            idx.to_pocketbase_sql("users"),
            "CREATE UNIQUE INDEX `idx_email_pbc_1` ON `users` (`email`) WHERE `email` <> ''"
        );
        // round trip
        assert_eq!(Index::parse(&idx.to_pocketbase_sql("users")).unwrap(), idx);

        let idx = Index::parse(
            "CREATE INDEX idx ON posts (title) WHERE (published = TRUE OR views >= 10.5) AND NOT \"deleted\" IS NOT NULL AND note = 'it''s; fine'",
        )
        .unwrap();
        assert_eq!(
            idx.to_postgres_sql("p"),
            "CREATE INDEX \"idx\" ON p (\"title\") WHERE ( \"published\" = TRUE OR \"views\" >= 10.5 ) AND NOT \"deleted\" IS NOT NULL AND \"note\" = 'it''s; fine'"
        );
    }

    #[test]
    fn the_fields_an_index_reads() {
        let index = Index::parse(
            "CREATE INDEX i ON posts (lower(a), b) INCLUDE (c) WHERE d > 0 AND e = 'f'",
        )
        .unwrap();
        assert_eq!(
            index.fields().collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
        let index = Index::parse("CREATE INDEX i ON posts USING gin (fts('english', title, body))")
            .unwrap();
        assert_eq!(index.fields().collect::<Vec<_>>(), ["title", "body"]);
    }

    #[test]
    fn identity_indexes() {
        let parse = |raw: &str| Index::parse(raw).unwrap();
        let idx = parse("CREATE UNIQUE INDEX i ON users (Username COLLATE NOCASE)");
        assert!(idx.unique_on("username").is_some_and(|c| c.nocase));
        assert!(idx.covers_non_empty("username"));
        for raw in [
            "CREATE INDEX i ON users (username)",
            "CREATE UNIQUE INDEX i ON users (username, email)",
            "CREATE UNIQUE INDEX i ON users (email)",
            "CREATE UNIQUE INDEX i ON users (meta->>'username')",
        ] {
            assert!(parse(raw).unique_on("username").is_none(), "{raw}");
        }
        for (condition, covers) in [
            ("username != ''", true),
            ("'' <> username", true),
            ("verified = TRUE", false),
            ("email != ''", false),
            ("username != 'x'", false),
            ("username != '' AND verified = TRUE", false),
        ] {
            let idx = parse(&format!(
                "CREATE UNIQUE INDEX i ON users (username) WHERE {condition}"
            ));
            assert_eq!(idx.covers_non_empty("username"), covers, "{condition}");
        }
    }
}

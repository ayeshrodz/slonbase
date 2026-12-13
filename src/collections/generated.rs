//! Generated fields: a field's `generated` expression, over the record's other fields, kept by
//! PostgreSQL as a `GENERATED ALWAYS AS (...) STORED` column.
//!
//! The expression is a small language of its own, typed as it is read, and the SQL is written
//! from what was understood: nothing of the text reaches the database as SQL, and only
//! functions PostgreSQL holds immutable are used.

use super::model::{Collection, Field, FieldKind, Storage};
use crate::filter::quote_ident;

/// The most an expression may be, in characters.
pub const MAX_LENGTH: usize = 1000;
/// How deeply an expression may nest.
const MAX_DEPTH: u32 = 32;

/// What a part of an expression gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Text,
    /// A double.
    Float,
    /// A `bigint` or `numeric`.
    Exact,
    Bool,
    /// May be NULL (an empty date).
    Date,
}

impl Ty {
    fn is_number(self) -> bool {
        matches!(self, Ty::Float | Ty::Exact)
    }

    fn name(self) -> &'static str {
        match self {
            Ty::Text => "text",
            Ty::Float | Ty::Exact => "a number",
            Ty::Bool => "a boolean",
            Ty::Date => "a date",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Name(String),
    Text(String),
    Number(String),
    Symbol(&'static str),
}

/// An expression as SQL, and the names of the fields it reads.
#[derive(Debug)]
pub struct Compiled {
    pub sql: String,
    pub reads: Vec<String>,
}

/// Compiles the expression of `field`, a field of `c`.
pub fn compile(c: &Collection, field: &Field) -> Result<Compiled, String> {
    let wanted = match field.kind {
        FieldKind::Text(_) => Ty::Text,
        FieldKind::Number(_) if field.storage() == Storage::Number => Ty::Float,
        FieldKind::Number(_) => Ty::Exact,
        FieldKind::Bool(_) => Ty::Bool,
        FieldKind::Date(_) => Ty::Date,
        _ => return Err("Only text, number, bool and date fields can be generated.".into()),
    };
    if field.generated.chars().count() > MAX_LENGTH {
        return Err(format!("Must be at most {MAX_LENGTH} characters."));
    }
    let mut parser = Parser {
        c,
        field,
        tokens: tokenize(&field.generated)?,
        pos: 0,
        depth: 0,
        exact: wanted == Ty::Exact,
        reads: Vec::new(),
    };
    let (sql, ty) = parser.expression()?;
    if parser.pos < parser.tokens.len() {
        return Err("Unexpected text after the expression.".into());
    }
    if !(ty == wanted || (ty.is_number() && wanted.is_number())) {
        return Err(format!(
            "The expression gives {}, but the field holds {}.",
            ty.name(),
            wanted.name()
        ));
    }
    // the column is never NULL, except an empty date
    let sql = match field.storage() {
        Storage::Text => format!("COALESCE(({sql})::text, '')"),
        Storage::Number => format!("COALESCE(({sql})::double precision, 0)"),
        Storage::Integer => format!("COALESCE(({sql})::bigint, 0)"),
        Storage::Decimal => format!("COALESCE(({sql})::numeric, 0)"),
        Storage::Bool => format!("COALESCE({sql}, FALSE)"),
        Storage::Date => format!("({sql})::timestamptz"),
        Storage::Multi | Storage::Json | Storage::Vector | Storage::Geography => {
            return Err("This field can't be generated.".into());
        }
    };
    Ok(Compiled {
        sql,
        reads: parser.reads,
    })
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    const SYMBOLS: [&str; 17] = [
        "&&", "||", "!=", "<=", ">=", "=", "<", ">", "+", "-", "*", "/", "%", "!", "(", ")", ",",
    ];
    let mut tokens = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let used = if first.is_ascii_alphabetic() || first == '_' {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            tokens.push(Token::Name(rest[..end].to_string()));
            end
        } else if first.is_ascii_digit() {
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            let number = &rest[..end];
            if number.ends_with('.') || number.matches('.').count() > 1 {
                return Err(format!("{number:?} isn't a number."));
            }
            tokens.push(Token::Number(number.to_string()));
            end
        } else if first == '\'' || first == '"' {
            let mut value = String::new();
            let mut chars = rest.char_indices().skip(1);
            loop {
                match chars.next() {
                    Some((i, c)) if c == first => {
                        tokens.push(Token::Text(value));
                        break i + 1;
                    }
                    Some((_, '\\')) => match chars.next() {
                        Some((_, c)) if c == first || c == '\\' => value.push(c),
                        _ => return Err("Only the quote and \\ can follow a \\.".into()),
                    },
                    Some((_, '\0')) => return Err("A text can't hold a zero byte.".into()),
                    Some((_, c)) => value.push(c),
                    None => return Err("A text isn't closed.".into()),
                }
            }
        } else {
            let symbol = SYMBOLS
                .into_iter()
                .find(|s| rest.starts_with(s))
                .ok_or_else(|| format!("{first:?} isn't understood."))?;
            tokens.push(Token::Symbol(symbol));
            symbol.len()
        };
        rest = rest[used..].trim_start();
    }
    Ok(tokens)
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

type Part = (String, Ty);

struct Parser<'a> {
    c: &'a Collection,
    field: &'a Field,
    tokens: Vec<Token>,
    pos: usize,
    depth: u32,
    /// The result is exact, so floats are taken as numerics on the way in.
    exact: bool,
    reads: Vec<String>,
}

impl Parser<'_> {
    fn eat(&mut self, symbol: &str) -> bool {
        let found = matches!(self.tokens.get(self.pos), Some(Token::Symbol(s)) if *s == symbol);
        self.pos += usize::from(found);
        found
    }

    fn eat_any(&mut self, symbols: &[&'static str]) -> Option<&'static str> {
        symbols.iter().copied().find(|s| self.eat(s))
    }

    fn expect(&mut self, symbol: &str) -> Result<(), String> {
        if self.eat(symbol) {
            Ok(())
        } else {
            Err(format!("Expected {symbol:?}."))
        }
    }

    fn expression(&mut self) -> Result<Part, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("The expression nests too deeply.".into());
        }
        let part = self.or();
        self.depth -= 1;
        part
    }

    fn or(&mut self) -> Result<Part, String> {
        let mut left = self.and()?;
        while self.eat("||") {
            let right = self.and()?;
            left = logical(left, "OR", right)?;
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Part, String> {
        let mut left = self.comparison()?;
        while self.eat("&&") {
            let right = self.comparison()?;
            left = logical(left, "AND", right)?;
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Result<Part, String> {
        let (left, lt) = self.sum()?;
        let Some(op) = self.eat_any(&["=", "!=", "<=", ">=", "<", ">"]) else {
            return Ok((left, lt));
        };
        let (right, rt) = self.sum()?;
        if !(lt == rt || (lt.is_number() && rt.is_number())) {
            return Err(format!("Can't compare {} with {}.", lt.name(), rt.name()));
        }
        if lt == Ty::Bool && !matches!(op, "=" | "!=") {
            return Err("Booleans can only be compared with = and !=.".into());
        }
        let op = if op == "!=" { "<>" } else { op };
        // (an empty date compares as false)
        Ok((format!("COALESCE({left} {op} {right}, FALSE)"), Ty::Bool))
    }

    fn sum(&mut self) -> Result<Part, String> {
        let mut left = self.product()?;
        while let Some(op) = self.eat_any(&["+", "-"]) {
            let right = self.product()?;
            left = arithmetic(left, op, right)?;
        }
        Ok(left)
    }

    fn product(&mut self) -> Result<Part, String> {
        let mut left = self.unary()?;
        while let Some(op) = self.eat_any(&["*", "/", "%"]) {
            let right = self.unary()?;
            left = arithmetic(left, op, right)?;
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Part, String> {
        if let Some(op) = self.eat_any(&["-", "!"]) {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err("The expression nests too deeply.".into());
            }
            let (sql, ty) = self.unary()?;
            self.depth -= 1;
            return match op {
                "-" if ty.is_number() => Ok((format!("(- {sql})"), ty)),
                "!" if ty == Ty::Bool => Ok((format!("(NOT {sql})"), ty)),
                _ => Err(format!("{op:?} can't be applied to {}.", ty.name())),
            };
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Part, String> {
        let token = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        match token {
            Some(Token::Text(text)) => Ok((literal(&text), Ty::Text)),
            Some(Token::Number(n)) if n.contains('.') => Ok((format!("{n}::numeric"), Ty::Exact)),
            Some(Token::Number(n)) if n.parse::<i64>().is_ok() => {
                Ok((format!("{n}::bigint"), Ty::Exact))
            }
            Some(Token::Number(n)) => Ok((format!("{n}::numeric"), Ty::Exact)),
            Some(Token::Name(name)) if self.eat("(") => self.call(&name),
            Some(Token::Name(name)) => match name.as_str() {
                "true" => Ok(("TRUE".into(), Ty::Bool)),
                "false" => Ok(("FALSE".into(), Ty::Bool)),
                _ => self.column(&name),
            },
            Some(Token::Symbol("(")) => {
                let (sql, ty) = self.expression()?;
                self.expect(")")?;
                Ok((format!("({sql})"), ty))
            }
            Some(Token::Symbol(s)) => Err(format!("Unexpected {s:?}.")),
            None => Err("The expression ends too soon.".into()),
        }
    }

    fn column(&mut self, name: &str) -> Result<Part, String> {
        let c = self.c;
        let source = c
            .fields
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| format!("There is no field {name:?}."))?;
        if !source.generated.is_empty() {
            return Err(format!("{name:?} is generated itself and can't be read."));
        }
        if source.is_secret() {
            return Err(format!("{name:?} can't be read."));
        }
        // (the result is shown to whoever sees the record)
        let private = source.hidden || (c.is_auth() && source.name == "email");
        if private && !self.field.hidden {
            return Err(format!(
                "{name:?} isn't shown to everyone: only a hidden field can be generated from it."
            ));
        }
        let single = !matches!(source.storage(), Storage::Multi);
        let ty = match source.kind {
            FieldKind::Text(_) | FieldKind::Editor(_) | FieldKind::Email(_) | FieldKind::Url(_) => {
                Ty::Text
            }
            FieldKind::Select(_) | FieldKind::Relation(_) if single => Ty::Text,
            FieldKind::Number(_) if source.storage() == Storage::Number => Ty::Float,
            FieldKind::Number(_) => Ty::Exact,
            FieldKind::Bool(_) => Ty::Bool,
            FieldKind::Date(_) | FieldKind::Autodate(_) => Ty::Date,
            _ => return Err(format!("{name:?} can't be used in an expression.")),
        };
        self.reads.push(source.name.clone());
        let column = quote_ident(&source.name);
        Ok(if ty == Ty::Float && self.exact {
            (format!("{column}::numeric"), Ty::Exact)
        } else {
            (column, ty)
        })
    }

    /// A function, after its `(`.
    fn call(&mut self, function: &str) -> Result<Part, String> {
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                args.push(self.expression()?);
                if !self.eat(",") {
                    self.expect(")")?;
                    break;
                }
            }
        }
        let wrong = || Err(format!("Wrong arguments for {function}()."));
        let all = |wanted: fn(Ty) -> bool| args.iter().all(|(_, ty)| wanted(*ty));
        let number_ty = if args.iter().any(|(_, ty)| *ty == Ty::Float) {
            Ty::Float
        } else {
            Ty::Exact
        };
        let list = || {
            args.iter()
                .map(|(sql, _)| sql.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match (function, args.as_slice()) {
            ("concat", [_, ..]) if all(|ty| ty != Ty::Date) => {
                let parts: Vec<String> = args
                    .iter()
                    .map(|(sql, _)| format!("({sql})::text"))
                    .collect();
                Ok((format!("({})", parts.join(" || ")), Ty::Text))
            }
            ("lower" | "upper", [(sql, Ty::Text)]) => Ok((format!("{function}({sql})"), Ty::Text)),
            ("trim", [(sql, Ty::Text)]) => Ok((format!("btrim({sql})"), Ty::Text)),
            ("length", [(sql, Ty::Text)]) => Ok((format!("length({sql})::bigint"), Ty::Exact)),
            // (a regular expression can't use a case-insensitive field's collation)
            ("slug", [(sql, Ty::Text)]) => Ok((
                format!(
                    "btrim(regexp_replace(lower(({sql}) COLLATE \"default\"), \
                     '[^[:alnum:]]+', '-', 'g'), '-')"
                ),
                Ty::Text,
            )),
            ("abs" | "floor" | "ceil", [(sql, ty)]) if ty.is_number() => {
                Ok((format!("{function}({sql})"), *ty))
            }
            ("round", [(sql, ty)]) if ty.is_number() => Ok((format!("round({sql})"), *ty)),
            ("round", [(sql, ty), (digits, Ty::Exact)]) if ty.is_number() => {
                let digits = digits
                    .strip_suffix("::bigint")
                    .and_then(|d| d.parse::<u8>().ok())
                    .filter(|d| *d <= 18)
                    .ok_or("round() takes a number of decimals from 0 to 18.")?;
                Ok((format!("round(({sql})::numeric, {digits})"), Ty::Exact))
            }
            ("min" | "max", [_, _, ..]) if all(Ty::is_number) => {
                let sql_function = if function == "min" {
                    "LEAST"
                } else {
                    "GREATEST"
                };
                Ok((format!("{sql_function}({})", list()), number_ty))
            }
            ("if", [(when, Ty::Bool), (then, a), (other, b)])
                if a == b || (a.is_number() && b.is_number()) =>
            {
                let ty = if a == b { *a } else { Ty::Float };
                Ok((format!("CASE WHEN {when} THEN {then} ELSE {other} END"), ty))
            }
            ("year" | "month" | "day", [(sql, Ty::Date)]) => Ok((
                format!("COALESCE(extract({function} FROM ({sql}) AT TIME ZONE 'UTC'), 0)::bigint"),
                Ty::Exact,
            )),
            (
                "concat" | "lower" | "upper" | "trim" | "length" | "slug" | "abs" | "floor"
                | "ceil" | "round" | "min" | "max" | "if" | "year" | "month" | "day",
                _,
            ) => wrong(),
            _ => Err(format!("There is no function {function}().")),
        }
    }
}

fn logical((left, lt): Part, op: &str, (right, rt): Part) -> Result<Part, String> {
    if lt != Ty::Bool || rt != Ty::Bool {
        return Err("&& and || need booleans.".into());
    }
    Ok((format!("({left} {op} {right})"), Ty::Bool))
}

fn arithmetic((left, lt): Part, op: &str, (right, rt): Part) -> Result<Part, String> {
    if !lt.is_number() || !rt.is_number() {
        return Err(format!("{op:?} needs numbers (concat() joins text)."));
    }
    let ty = if lt == Ty::Float || rt == Ty::Float {
        Ty::Float
    } else {
        Ty::Exact
    };
    // dividing by zero gives 0, as an empty number is 0
    let sql = match op {
        "/" if ty == Ty::Exact => {
            format!("COALESCE(({left})::numeric / NULLIF({right}, 0), 0)")
        }
        "/" => format!("COALESCE({left} / NULLIF({right}, 0), 0)"),
        // (doubles have no remainder of their own)
        "%" => {
            let back = if ty == Ty::Float {
                "::double precision"
            } else {
                ""
            };
            format!("COALESCE(({left})::numeric % NULLIF(({right})::numeric, 0), 0){back}")
        }
        _ => format!("({left} {op} {right})"),
    };
    Ok((sql, ty))
}

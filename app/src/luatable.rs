//! A reader for the table literals of WoW SavedVariables files (`Name = { ... }`). It parses one named top-level
//! table in full (optionally only some of its keys) and skips every other top-level assignment without building
//! it, so a large file with many tables is read in one linear pass. Errors name a byte offset only, never content.

use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Error)]
#[error("invalid Lua table at byte {at}: {reason}")]
pub struct LuaError {
    pub at: usize,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LuaValue {
    Nil,
    Bool(bool),
    Number(f64),
    Str(String),
    Table(LuaTable),
}

impl LuaValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&LuaTable> {
        match self {
            Self::Table(t) => Some(t),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum LuaKey {
    Str(String),
    Int(i64),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LuaTable {
    pub entries: BTreeMap<LuaKey, LuaValue>,
}

impl LuaTable {
    pub fn get(&self, key: &str) -> Option<&LuaValue> {
        self.entries.get(&LuaKey::Str(key.to_owned()))
    }
}

/// Reads the top-level assignment `global = { ... }` of `src`. Inside it, only the string keys in `wanted` are
/// kept (all keys when `wanted` is `None`). Every other top-level assignment is skipped. Returns `None` when the
/// global is absent or is not a table.
pub fn read_global_table(
    src: &str,
    global: &str,
    wanted: Option<&[&str]>,
) -> Result<Option<LuaTable>, LuaError> {
    let mut p = Parser::new(src);
    let mut found = None;
    loop {
        p.skip_space()?;
        if p.at_end() {
            break;
        }
        let name = p.read_identifier()?;
        p.skip_space()?;
        p.expect(b'=')?;
        p.skip_space()?;
        if name == global && p.peek() == Some(b'{') {
            found = Some(p.parse_table(wanted)?);
        } else {
            p.skip_value()?;
        }
        p.skip_optional_separator()?;
    }
    Ok(found)
}

/// Reads the first top-level `local <name> = { ... }` table of `src` (after `local _, ns = ...`), keeping only
/// string keys in `wanted` (or all keys when `wanted` is `None`). Trailing Lua statements after the closing `}`
/// are ignored.
pub fn read_local_table(
    src: &str,
    local_name: &str,
    wanted: Option<&[&str]>,
) -> Result<Option<LuaTable>, LuaError> {
    let mut offset = 0usize;
    for raw_line in src.split_inclusive('\n') {
        let trimmed = raw_line.trim_start();
        if let Some(after_local) = trimmed.strip_prefix("local") {
            if after_local.starts_with(char::is_whitespace) {
                let after_ws = after_local.trim_start();
                if let Some(after_name) = after_ws.strip_prefix(local_name) {
                    let after_name_ws = after_name.trim_start();
                    if let Some(after_eq) = after_name_ws.strip_prefix('=') {
                        let after_eq_ws = after_eq.trim_start();
                        if after_eq_ws.starts_with('{') {
                            let brace_offset = offset + (raw_line.len() - after_eq_ws.len());
                            let mut p = Parser {
                                src: src.as_bytes(),
                                pos: brace_offset,
                                depth: 0,
                            };
                            return p.parse_table(wanted).map(Some);
                        }
                    }
                }
            }
        }
        offset += raw_line.len();
    }
    Ok(None)
}

/// The deepest table nesting the parser accepts. A deeper file is an error, not a stack overflow: the release build
/// aborts on panic, so the recursion must stop before the stack runs out.
const MAX_TABLE_DEPTH: usize = 64;

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    /// How many tables enclose the current position.
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn err<T>(&self, reason: &'static str) -> Result<T, LuaError> {
        Err(LuaError {
            at: self.pos,
            reason,
        })
    }

    fn at_end(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.src.get(self.pos + offset).copied()
    }

    /// Skips whitespace, `-- line` comments and `--[[ block ]]` comments.
    fn skip_space(&mut self) -> Result<(), LuaError> {
        loop {
            match self.peek() {
                Some(b) if b.is_ascii_whitespace() => self.pos += 1,
                Some(b'-') if self.peek_at(1) == Some(b'-') => {
                    self.pos += 2;
                    if self.peek() == Some(b'[') && self.peek_at(1) == Some(b'[') {
                        self.pos += 2;
                        self.skip_past(b"]]")?;
                    } else {
                        while let Some(b) = self.peek() {
                            self.pos += 1;
                            if b == b'\n' {
                                break;
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn skip_past(&mut self, needle: &[u8]) -> Result<(), LuaError> {
        while self.pos + needle.len() <= self.src.len() {
            if &self.src[self.pos..self.pos + needle.len()] == needle {
                self.pos += needle.len();
                return Ok(());
            }
            self.pos += 1;
        }
        self.err("unterminated block comment")
    }

    fn expect(&mut self, byte: u8) -> Result<(), LuaError> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            self.err("unexpected character")
        }
    }

    fn skip_optional_separator(&mut self) -> Result<(), LuaError> {
        self.skip_space()?;
        if matches!(self.peek(), Some(b',') | Some(b';')) {
            self.pos += 1;
        }
        Ok(())
    }

    fn read_identifier(&mut self) -> Result<String, LuaError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return self.err("expected a name");
        }
        Ok(String::from_utf8_lossy(&self.src[start..self.pos]).into_owned())
    }

    /// Parses `{ ... }`. `wanted` filters the string keys of this table only. Nesting deeper than
    /// [`MAX_TABLE_DEPTH`] is an error.
    fn parse_table(&mut self, wanted: Option<&[&str]>) -> Result<LuaTable, LuaError> {
        if self.depth >= MAX_TABLE_DEPTH {
            return self.err("tables nested too deeply");
        }
        self.depth += 1;
        let result = self.parse_table_body(wanted);
        self.depth -= 1;
        result
    }

    fn parse_table_body(&mut self, wanted: Option<&[&str]>) -> Result<LuaTable, LuaError> {
        self.expect(b'{')?;
        let mut table = LuaTable::default();
        let mut next_index: i64 = 1;
        loop {
            self.skip_space()?;
            match self.peek() {
                None => return self.err("unterminated table"),
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(table);
                }
                Some(b'[') => {
                    self.pos += 1;
                    self.skip_space()?;
                    let key = match self.peek() {
                        Some(b'"') | Some(b'\'') => LuaKey::Str(self.parse_string()?),
                        _ => {
                            let number = self.parse_number()?;
                            if number.fract() != 0.0 {
                                return self.err("table key must be an integer or a string");
                            }
                            LuaKey::Int(number as i64)
                        }
                    };
                    self.skip_space()?;
                    self.expect(b']')?;
                    self.skip_space()?;
                    self.expect(b'=')?;
                    self.keep_or_skip(&mut table, key, wanted)?;
                }
                Some(_) if self.is_named_field() => {
                    let name = self.read_identifier()?;
                    self.skip_space()?;
                    self.expect(b'=')?;
                    self.keep_or_skip(&mut table, LuaKey::Str(name), wanted)?;
                }
                Some(_) => {
                    let key = LuaKey::Int(next_index);
                    next_index += 1;
                    self.keep_or_skip(&mut table, key, None)?;
                }
            }
            self.skip_optional_separator()?;
        }
    }

    /// True when the next tokens are `name =` (and not `name ==`).
    fn is_named_field(&self) -> bool {
        let mut i = self.pos;
        while i < self.src.len() && (self.src[i].is_ascii_alphanumeric() || self.src[i] == b'_') {
            i += 1;
        }
        if i == self.pos {
            return false;
        }
        while i < self.src.len() && self.src[i].is_ascii_whitespace() {
            i += 1;
        }
        i < self.src.len() && self.src[i] == b'=' && self.src.get(i + 1) != Some(&b'=')
    }

    fn keep_or_skip(
        &mut self,
        table: &mut LuaTable,
        key: LuaKey,
        wanted: Option<&[&str]>,
    ) -> Result<(), LuaError> {
        self.skip_space()?;
        let keep = match (&key, wanted) {
            (LuaKey::Str(name), Some(list)) => list.contains(&name.as_str()),
            _ => true,
        };
        if keep {
            let value = self.parse_value()?;
            table.entries.insert(key, value);
        } else {
            self.skip_value()?;
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<LuaValue, LuaError> {
        self.skip_space()?;
        match self.peek() {
            Some(b'{') => Ok(LuaValue::Table(self.parse_table(None)?)),
            Some(b'"') | Some(b'\'') => Ok(LuaValue::Str(self.parse_string()?)),
            Some(b) if b.is_ascii_digit() || b == b'-' || b == b'.' => {
                Ok(LuaValue::Number(self.parse_number()?))
            }
            Some(b) if b.is_ascii_alphabetic() => match self.read_identifier()?.as_str() {
                "true" => Ok(LuaValue::Bool(true)),
                "false" => Ok(LuaValue::Bool(false)),
                "nil" => Ok(LuaValue::Nil),
                _ => self.err("unsupported bare word"),
            },
            _ => self.err("expected a value"),
        }
    }

    fn parse_number(&mut self) -> Result<f64, LuaError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let text = std::str::from_utf8(&self.src[start..self.pos]).unwrap_or_default();
        let parsed = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))
        {
            i64::from_str_radix(hex, 16).ok().map(|v| v as f64)
        } else {
            text.parse::<f64>().ok()
        };
        parsed.map_or_else(|| self.err("malformed number"), Ok)
    }

    fn parse_string(&mut self) -> Result<String, LuaError> {
        let quote = self.peek().ok_or(LuaError {
            at: self.pos,
            reason: "expected a string",
        })?;
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return self.err("unterminated string");
            };
            self.pos += 1;
            if b == quote {
                break;
            }
            if b != b'\\' {
                out.push(b);
                continue;
            }
            let Some(esc) = self.peek() else {
                return self.err("unterminated escape");
            };
            self.pos += 1;
            match esc {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'v' => out.push(0x0b),
                b'\n' => out.push(b'\n'),
                b'0'..=b'9' => {
                    let mut value: u32 = u32::from(esc - b'0');
                    for _ in 0..2 {
                        match self.peek() {
                            Some(d) if d.is_ascii_digit() => {
                                value = value * 10 + u32::from(d - b'0');
                                self.pos += 1;
                            }
                            _ => break,
                        }
                    }
                    out.push(u8::try_from(value).unwrap_or(b'?'));
                }
                other => out.push(other),
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Advances past one value without building it.
    fn skip_value(&mut self) -> Result<(), LuaError> {
        self.skip_space()?;
        match self.peek() {
            Some(b'{') => self.skip_table(),
            Some(b'"') | Some(b'\'') => self.parse_string().map(|_| ()),
            Some(_) => {
                while let Some(b) = self.peek() {
                    if b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'}' | b']') {
                        break;
                    }
                    self.pos += 1;
                }
                Ok(())
            }
            None => self.err("expected a value"),
        }
    }

    fn skip_table(&mut self) -> Result<(), LuaError> {
        let mut depth = 0usize;
        loop {
            self.skip_space()?;
            match self.peek() {
                None => return self.err("unterminated table"),
                Some(b'{') => {
                    depth += 1;
                    self.pos += 1;
                }
                Some(b'}') => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Some(b'"') | Some(b'\'') => {
                    self.parse_string()?;
                }
                Some(_) => self.pos += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait IntGet {
        fn get_int(&self, key: i64) -> Option<&LuaValue>;
    }

    impl IntGet for LuaTable {
        fn get_int(&self, key: i64) -> Option<&LuaValue> {
            self.entries.get(&LuaKey::Int(key))
        }
    }

    const SAMPLE: &str = r#"-- saved by the game
AgioHistoryDB = {
  ["rows"] = { 1, 2, 3, "} not a close" },
}
AgioDB = {
  ["version"] = 3,
  ["accountCharacters"] = {
    ["Testchar@testrealm"] = {
      ["faction"] = "Horde",
      ["seen"] = 1796129289,
      ["name"] = "Testchar",
      ["realm"] = "testrealm",
      ["note"] = "quote \" and newline \n ok",
    },
  },
  ["historyWanted"] = { version = 1, writtenAt = 1796129300, items = { [2589] = "requested", [6532] = "relevant" } },
  ["big"] = { [1] = { [2] = { [3] = "deep" } } },
}
AgioLogDB = { ["entries"] = {} }
"#;

    #[test]
    fn reads_only_the_wanted_keys_of_the_named_table() {
        let table = read_global_table(SAMPLE, "AgioDB", Some(&["historyWanted"]))
            .expect("parses")
            .expect("present");
        assert!(table.get("historyWanted").is_some());
        assert!(table.get("accountCharacters").is_none());
        assert!(table.get("version").is_none());
    }

    #[test]
    fn parses_nested_tables_strings_numbers_and_escapes() {
        let table = read_global_table(SAMPLE, "AgioDB", None)
            .expect("parses")
            .expect("present");
        let chars = table
            .get("accountCharacters")
            .and_then(LuaValue::as_table)
            .expect("table");
        let char_rec = chars
            .get("Testchar@testrealm")
            .and_then(LuaValue::as_table)
            .expect("record");
        assert_eq!(
            char_rec.get("faction").and_then(LuaValue::as_str),
            Some("Horde")
        );
        assert_eq!(
            char_rec.get("seen").and_then(LuaValue::as_number),
            Some(1796129289.0)
        );
        assert_eq!(
            char_rec.get("note").and_then(LuaValue::as_str),
            Some("quote \" and newline \n ok")
        );
    }

    #[test]
    fn other_tables_before_and_after_are_skipped_even_with_braces_in_strings() {
        let history = read_global_table(SAMPLE, "AgioHistoryDB", None)
            .expect("parses")
            .expect("present");
        assert!(history.get("rows").is_some());
        let log = read_global_table(SAMPLE, "AgioLogDB", None)
            .expect("parses")
            .expect("present");
        assert!(log.get("entries").is_some());
    }

    #[test]
    fn integer_keys_and_nested_indexes_are_kept() {
        let table = read_global_table(SAMPLE, "AgioDB", None)
            .expect("parses")
            .expect("present");
        let big = table.get("big").and_then(LuaValue::as_table).expect("big");
        let one = big.get_int(1).and_then(LuaValue::as_table).expect("[1]");
        let two = one.get_int(2).and_then(LuaValue::as_table).expect("[2]");
        assert_eq!(two.get_int(3).and_then(LuaValue::as_str), Some("deep"));
    }

    #[test]
    fn absent_global_is_none_not_an_error() {
        assert_eq!(
            read_global_table(SAMPLE, "NoSuchDB", None).expect("parses"),
            None
        );
    }

    #[test]
    fn truncated_file_is_an_error_without_content() {
        let truncated =
            "AgioDB = { [\"accountCharacters\"] = { [\"Name@realm\"] = { [\"seen\"] = 12";
        let err = read_global_table(truncated, "AgioDB", None).expect_err("truncated");
        assert!(!err.to_string().contains("Name@realm"));
    }

    #[test]
    fn a_deeply_nested_table_is_an_error_not_a_stack_overflow() {
        let depth = MAX_TABLE_DEPTH + 40;
        let nested = format!("AgioDB = {}1{}", "{a=".repeat(depth), "}".repeat(depth));
        let err = read_global_table(&nested, "AgioDB", None).expect_err("too deep");
        assert!(err.to_string().contains("nested too deeply"), "{err}");
    }

    #[test]
    fn nesting_up_to_the_limit_is_read() {
        let depth = MAX_TABLE_DEPTH - 1;
        let nested = format!("AgioDB = {}1{}", "{a=".repeat(depth), "}".repeat(depth));
        assert!(read_global_table(&nested, "AgioDB", None)
            .expect("within the limit")
            .is_some());
    }

    #[test]
    fn empty_file_has_no_globals() {
        assert_eq!(read_global_table("", "AgioDB", None).expect("ok"), None);
    }

    #[test]
    fn block_comments_are_skipped() {
        let src = "--[[ AgioDB = { x } ]]\nAgioDB = { [\"v\"] = true }";
        let table = read_global_table(src, "AgioDB", None)
            .expect("parses")
            .expect("present");
        assert_eq!(table.get("v"), Some(&LuaValue::Bool(true)));
    }

    #[test]
    fn read_local_table_parses_local_book_and_ignores_trailing_code() {
        let src = concat!(
            "-- Generated by agio-sync.\n",
            "local _, ns = ...\n",
            "local book = {\n",
            "  series = { region = \"us\", ruleset = \"normal\", faction = \"horde\" },\n",
            "  items = { data = { [25] = { 1, 2 }, [100] = { 3, 4 } } },\n",
            "}\n",
            "if type(ns) == \"table\" then\n",
            "  ns.PricebookData = book\n",
            "end\n",
            "return book\n",
        );
        let table = read_local_table(src, "book", Some(&["series", "items"]))
            .expect("parses")
            .expect("present");
        let series = table
            .get("series")
            .and_then(LuaValue::as_table)
            .expect("series");
        assert_eq!(series.get("region").and_then(LuaValue::as_str), Some("us"));
        let items = table
            .get("items")
            .and_then(LuaValue::as_table)
            .expect("items");
        let data = items
            .get("data")
            .and_then(LuaValue::as_table)
            .expect("data");
        assert!(data.get_int(25).is_some());
        assert!(data.get_int(100).is_some());
    }
}

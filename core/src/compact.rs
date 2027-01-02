//! The compact form of the price rows and of the price history ("Compact format 1").
//!
//! The addon owns the format: `docs/spec.md` ("Compact files") names the contract, and `core/tests/fixtures` has its test
//! vectors. This module is pure. It turns the text of a present file into its compact text and back:
//!
//! - [`compact_text`] replaces each table of rows. A table that does not fit stays as it is, with the reason.
//! - [`expand_text`] gives the present form of a compact text, so every reader of the app reads one form.
//!
//! Numbers are handled as exact decimals, never as floats. Each packed block and each packed history text is read back and
//! compared before it is used, so a mistake here leaves a table in the present form and never gives a wrong price.

use std::borrow::Cow;
use std::fmt::{self, Write as FmtWrite};
use thiserror::Error;

/// The number of the format this module reads and writes: `compact` in the files, `packed_format` in the addon's manifest.
pub const COMPACT_FORMAT: u64 = 1;

const RADIX: u64 = 90;
const DIGITS: &[u8; 90] =
    b"!#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[]^_abcdefghijklmnopqrstuvwxyz{}~";
const BLOCK_ROWS: usize = 64;
const MAX_COLUMNS: usize = 40;
const MAX_DECIMALS: u32 = 6;
const MAX_ID: u64 = 40_000_000;
const SUFFIX_ZERO: i64 = 1_048_576;
const SUFFIX_SPAN: u64 = 2_097_152;
/// 90^8: a whole number of a column and a written value stay under it.
const VALUE_LIMIT: i64 = 4_304_672_100_000_000;
/// 10^14: a key and a value of a history point stay under it.
const POINT_LIMIT: i64 = 100_000_000_000_000;
/// A history number ends with a digit under this one; the digits from it up say that more follow.
const HALF: u64 = 45;

/// Why a table has no compact form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfit {
    /// A key that is not `id` or `id:suffix`, or that is outside the limits.
    Key,
    /// The same key twice.
    DuplicateKey,
    /// A value that the format cannot hold exactly.
    Value,
    /// No columns, or too many.
    Columns,
    /// The text of the table is not the one that Agio Sync and the Vault write.
    Layout,
    /// The packed text did not read back as the same data.
    ReadBack,
}

impl Unfit {
    /// The reason, for the logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::DuplicateKey => "duplicate_key",
            Self::Value => "value",
            Self::Columns => "columns",
            Self::Layout => "layout",
            Self::ReadBack => "read_back",
        }
    }
}

/// Why a compact text cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CompactError {
    #[error("unknown compact format")]
    Form,
    #[error("broken compact table: {0}")]
    Broken(&'static str),
}

/// Which table of a file has a compact form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    /// Each `data` table: the active file, the houses and the realm slots.
    Prices,
    /// The `items` table of the history.
    History,
}

// ---------------------------------------------------------------------------
// Digits and numbers
// ---------------------------------------------------------------------------

const fn digit_values() -> [u8; 256] {
    let mut values = [u8::MAX; 256];
    let mut i = 0;
    while i < DIGITS.len() {
        values[DIGITS[i] as usize] = i as u8;
        i += 1;
    }
    values
}

static DIGIT_VALUES: [u8; 256] = digit_values();

fn digit_value(byte: u8) -> Option<u64> {
    match DIGIT_VALUES[usize::from(byte)] {
        u8::MAX => None,
        value => Some(u64::from(value)),
    }
}

fn push_digit(out: &mut String, value: u64) {
    out.push(char::from(DIGITS[(value % RADIX) as usize]));
}

/// Writes `value` in `width` digits, the most significant first.
fn push_number(out: &mut String, value: u64, width: usize) {
    let mut digits = [DIGITS[0]; 16];
    let mut rest = value;
    for slot in digits[..width].iter_mut().rev() {
        *slot = DIGITS[(rest % RADIX) as usize];
        rest /= RADIX;
    }
    out.extend(digits[..width].iter().map(|byte| char::from(*byte)));
}

/// The digits that a number needs; 0 needs none.
fn width_of(value: u64) -> usize {
    let mut width = 0;
    let mut rest = value;
    while rest > 0 {
        width += 1;
        rest /= RADIX;
    }
    width
}

/// An exact decimal: `whole / 10^decimals`, with no zero at the end of the decimals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decimal {
    whole: i64,
    decimals: u32,
}

impl Decimal {
    fn new(whole: i64, decimals: u32) -> Self {
        let (mut whole, mut decimals) = (whole, decimals);
        while decimals > 0 && whole % 10 == 0 {
            whole /= 10;
            decimals -= 1;
        }
        Self { whole, decimals }
    }

    /// Reads a plain or an exponent number (`12`, `-0.25`, `1e-6`). `None` for any other text and for a number that the
    /// format cannot hold exactly.
    fn parse(text: &str) -> Option<Self> {
        let (negative, rest) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
            None => (rest, 0),
        };
        let (int, fraction) = match mantissa.split_once('.') {
            Some((_, "")) => return None,
            Some(parts) => parts,
            None => (mantissa, ""),
        };
        if int.is_empty() || !(-40..=40).contains(&exponent) {
            return None;
        }
        let mut value: i128 = 0;
        for byte in int.bytes().chain(fraction.bytes()) {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value
                .checked_mul(10)?
                .checked_add(i128::from(byte - b'0'))?;
        }
        let mut scale = i32::try_from(fraction.len()).ok()? - exponent;
        while value != 0 && scale > 0 && value % 10 == 0 {
            value /= 10;
            scale -= 1;
        }
        if value == 0 {
            scale = 0;
        }
        while scale < 0 {
            value = value.checked_mul(10)?;
            scale += 1;
        }
        let decimals = u32::try_from(scale).ok()?;
        let whole = i64::try_from(value).ok()?;
        if decimals > MAX_DECIMALS || whole >= VALUE_LIMIT {
            return None;
        }
        Some(Self {
            whole: if negative { -whole } else { whole },
            decimals,
        })
    }

    /// The value as a whole number of `10^-decimals`, `None` when it is over the limit.
    fn scaled(self, decimals: u32) -> Option<i64> {
        let factor = 10i64.checked_pow(decimals.checked_sub(self.decimals)?)?;
        let whole = self.whole.checked_mul(factor)?;
        (whole.abs() < VALUE_LIMIT).then_some(whole)
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.decimals == 0 {
            return write!(f, "{}", self.whole);
        }
        let factor = 10u64.pow(self.decimals);
        let magnitude = self.whole.unsigned_abs();
        let sign = if self.whole < 0 { "-" } else { "" };
        write!(
            f,
            "{sign}{}.{:0width$}",
            magnitude / factor,
            magnitude % factor,
            width = self.decimals as usize
        )
    }
}

// ---------------------------------------------------------------------------
// Price rows: packing
// ---------------------------------------------------------------------------

/// The key of a row: an item, or an item with a suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RowKey {
    id: u64,
    suffix: Option<i64>,
}

/// Plain decimal digits with no zero at the left.
fn plain_number(text: &str) -> Option<u64> {
    if text.is_empty()
        || !text.bytes().all(|byte| byte.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return None;
    }
    text.parse().ok()
}

impl RowKey {
    fn parse(text: &str) -> Option<Self> {
        let (id, suffix) = match text.split_once(':') {
            Some((id, suffix)) => (id, Some(suffix)),
            None => (text, None),
        };
        let id = plain_number(id).filter(|id| (1..=MAX_ID).contains(id))?;
        let suffix = match suffix {
            None => None,
            Some(text) => {
                let (negative, digits) = match text.strip_prefix('-') {
                    Some(digits) => (true, digits),
                    None => (false, text),
                };
                let value = i64::try_from(plain_number(digits)?).ok()?;
                if value >= SUFFIX_ZERO || (negative && value == 0) {
                    return None;
                }
                Some(if negative { -value } else { value })
            }
        };
        Some(Self { id, suffix })
    }

    /// The number of the key in the `first` list.
    fn first(self) -> u64 {
        match self.suffix {
            None => self.id,
            Some(suffix) => {
                self.id * SUFFIX_SPAN + u64::try_from(suffix + SUFFIX_ZERO).unwrap_or(0)
            }
        }
    }
}

/// The rows of the items, or those of the items with a suffix, in blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactSection {
    pub first: Vec<u64>,
    pub blocks: Vec<String>,
}

/// The compact form of one table of price rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactRows {
    pub count: usize,
    pub columns: usize,
    pub base: CompactSection,
    pub variants: CompactSection,
}

/// Writes one column of a block: its header to `headers`, and what its rows need to be written: the width, and the base
/// that is taken from each value.
fn column_header(
    values: impl Iterator<Item = Option<Decimal>> + Clone,
    headers: &mut String,
) -> Result<(usize, i64, u32), Unfit> {
    let decimals = values
        .clone()
        .flatten()
        .map(|value| value.decimals)
        .max()
        .unwrap_or(0);
    let mut range: Option<(i64, i64)> = None;
    let mut missing = false;
    for value in values {
        let Some(value) = value else {
            missing = true;
            continue;
        };
        let whole = value.scaled(decimals).ok_or(Unfit::Value)?;
        range = Some(range.map_or((whole, whole), |(low, high)| {
            (low.min(whole), high.max(whole))
        }));
    }
    let Some((low, high)) = range else {
        headers.push_str("!!!");
        return Ok((0, 0, 0));
    };
    let largest = high - low + 1;
    if largest >= VALUE_LIMIT {
        return Err(Unfit::Value);
    }
    let width = if low == high && !missing {
        0
    } else {
        width_of(largest.unsigned_abs())
    };
    let base = low.unsigned_abs();
    let base_width = width_of(base).max(1);
    push_digit(headers, width as u64);
    push_digit(headers, base_width as u64);
    let negative = if low < 0 { MAX_DECIMALS + 1 } else { 0 };
    push_digit(headers, u64::from(decimals + negative));
    push_number(headers, base, base_width);
    Ok((width, low, decimals))
}

fn written(value: Option<Decimal>, base: i64, decimals: u32) -> Result<u64, Unfit> {
    match value {
        None => Ok(0),
        Some(value) => {
            let whole = value.scaled(decimals).ok_or(Unfit::Value)?;
            u64::try_from(whole - base + 1).map_err(|_| Unfit::Value)
        }
    }
}

/// One block. `values` has the rows one after the other, `columns` values each.
fn pack_block(
    keys: &[RowKey],
    values: &[Option<Decimal>],
    columns: usize,
) -> Result<String, Unfit> {
    let mut headers = String::new();
    let mut body = String::new();
    let whole = |number: i64| {
        Some(Decimal {
            whole: number,
            decimals: 0,
        })
    };
    let ids = keys.iter().map(|key| whole(key.id as i64));
    let id_column = column_header(ids.clone(), &mut headers)?;
    let has_suffix = keys.first().is_some_and(|key| key.suffix.is_some());
    let suffixes = keys.iter().map(|key| whole(key.suffix.unwrap_or(0)));
    let suffix_column = if has_suffix {
        Some(column_header(suffixes.clone(), &mut headers)?)
    } else {
        None
    };
    for (id, suffix) in ids.zip(suffixes) {
        push_number(&mut body, written(id, id_column.1, 0)?, id_column.0);
        if let Some((width, base, _)) = suffix_column {
            push_number(&mut body, written(suffix, base, 0)?, width);
        }
    }
    for column in 0..columns {
        let cells = values.iter().skip(column).step_by(columns).copied();
        let (width, base, decimals) = column_header(cells.clone(), &mut headers)?;
        if width > 0 {
            for cell in cells {
                push_number(&mut body, written(cell, base, decimals)?, width);
            }
        }
    }
    let mut block = String::with_capacity(4 + headers.len() + body.len());
    push_number(&mut block, keys.len() as u64, 2);
    push_number(&mut block, headers.len() as u64, 2);
    block.push_str(&headers);
    block.push_str(&body);
    Ok(block)
}

fn pack_section(rows: &[(RowKey, &str)], columns: usize) -> Result<CompactSection, Unfit> {
    let mut section = CompactSection::default();
    for chunk in rows.chunks(BLOCK_ROWS) {
        let keys: Vec<RowKey> = chunk.iter().map(|(key, _)| *key).collect();
        let mut values: Vec<Option<Decimal>> = Vec::with_capacity(chunk.len() * columns);
        for (_, text) in chunk {
            let mut fields = text.split(',');
            for _ in 0..columns {
                values.push(match fields.next() {
                    None | Some("") => None,
                    Some(field) => Some(Decimal::parse(field).ok_or(Unfit::Value)?),
                });
            }
        }
        let block = pack_block(&keys, &values, columns)?;
        let has_suffix = keys.first().is_some_and(|key| key.suffix.is_some());
        let same = unpack_block(&block, has_suffix, columns)
            .is_ok_and(|(read_keys, read)| read_keys == keys && read == values);
        if !same {
            return Err(Unfit::ReadBack);
        }
        if let Some(key) = keys.first() {
            section.first.push(key.first());
        }
        section.blocks.push(block);
    }
    Ok(section)
}

/// Packs the rows of one table: each key with its present text (`v1,v2,...`), in any order.
pub fn pack_rows(rows: &[(&str, &str)], columns: usize) -> Result<CompactRows, Unfit> {
    if columns == 0 || columns > MAX_COLUMNS {
        return Err(Unfit::Columns);
    }
    let mut base = Vec::new();
    let mut variants = Vec::new();
    for (key, text) in rows {
        let key = RowKey::parse(key).ok_or(Unfit::Key)?;
        if key.suffix.is_some() {
            variants.push((key, *text));
        } else {
            base.push((key, *text));
        }
    }
    for section in [&mut base, &mut variants] {
        section.sort_unstable_by_key(|(key, _)| *key);
        if section.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Unfit::DuplicateKey);
        }
    }
    Ok(CompactRows {
        count: rows.len(),
        columns,
        base: pack_section(&base, columns)?,
        variants: pack_section(&variants, columns)?,
    })
}

// ---------------------------------------------------------------------------
// Price rows: reading
// ---------------------------------------------------------------------------

struct Digits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Digits<'_> {
    fn number(&mut self, width: usize) -> Result<u64, CompactError> {
        let end = self.at + width;
        let digits = self
            .bytes
            .get(self.at..end)
            .ok_or(CompactError::Broken("a text ends early"))?;
        self.at = end;
        digits.iter().try_fold(0u64, |value, byte| {
            let digit =
                digit_value(*byte).ok_or(CompactError::Broken("a character is not a digit"))?;
            value
                .checked_mul(RADIX)
                .and_then(|value| value.checked_add(digit))
                .ok_or(CompactError::Broken("a number is too large"))
        })
    }

    fn free_number(&mut self) -> Result<u64, CompactError> {
        let mut value = 0u64;
        let mut factor = 1u64;
        loop {
            let digit = self.number(1)?;
            let part = if digit >= HALF { digit - HALF } else { digit };
            value = part
                .checked_mul(factor)
                .and_then(|part| value.checked_add(part))
                .ok_or(CompactError::Broken("a number is too large"))?;
            if digit < HALF {
                return Ok(value);
            }
            factor = factor
                .checked_mul(HALF)
                .ok_or(CompactError::Broken("a number is too large"))?;
        }
    }

    fn signed_number(&mut self) -> Result<i64, CompactError> {
        let value = self.free_number()?;
        let half =
            i64::try_from(value / 2).map_err(|_| CompactError::Broken("a number is too large"))?;
        Ok(if value % 2 == 1 { -half - 1 } else { half })
    }
}

struct ColumnHeader {
    width: usize,
    /// The base and its decimals; `None` when no row has a value.
    base: Option<(i64, u32)>,
}

/// Reads the headers of a block and checks that its length is the one they say.
fn block_headers(
    block: &str,
    key_columns: usize,
    columns: usize,
) -> Result<(usize, Vec<ColumnHeader>, Digits<'_>), CompactError> {
    let mut digits = Digits {
        bytes: block.as_bytes(),
        at: 0,
    };
    let rows = digits.number(2)? as usize;
    let stop = digits.number(2)? as usize + 4;
    if rows == 0 || rows > BLOCK_ROWS {
        return Err(CompactError::Broken("the rows of a block"));
    }
    let mut headers = Vec::with_capacity(key_columns + columns);
    for _ in 0..key_columns + columns {
        let width = digits.number(1)? as usize;
        let base_width = digits.number(1)? as usize;
        let form = digits.number(1)? as u32;
        if width > 8 || base_width > 8 || form > 2 * MAX_DECIMALS + 1 {
            return Err(CompactError::Broken("the header of a column"));
        }
        let base = if base_width == 0 {
            None
        } else {
            let base = digits.number(base_width)? as i64;
            Some(if form > MAX_DECIMALS {
                (-base, form - MAX_DECIMALS - 1)
            } else {
                (base, form)
            })
        };
        if base.is_none() && width > 0 {
            return Err(CompactError::Broken("the header of a column"));
        }
        headers.push(ColumnHeader { width, base });
    }
    let row_width: usize = headers.iter().map(|header| header.width).sum();
    if digits.at != stop || block.len() != stop + rows * row_width {
        return Err(CompactError::Broken("the length of a block"));
    }
    Ok((rows, headers, digits))
}

impl ColumnHeader {
    fn read(&self, digits: &mut Digits<'_>) -> Result<Option<Decimal>, CompactError> {
        let Some((base, decimals)) = self.base else {
            return Ok(None);
        };
        let value = if self.width == 0 {
            1
        } else {
            digits.number(self.width)? as i64
        };
        Ok((value > 0).then(|| Decimal::new(base + value - 1, decimals)))
    }
}

type BlockRows = (Vec<RowKey>, Vec<Option<Decimal>>);

/// The keys and the values of a block, the values one row after the other.
fn unpack_block(block: &str, has_suffix: bool, columns: usize) -> Result<BlockRows, CompactError> {
    let key_columns = if has_suffix { 2 } else { 1 };
    let (rows, headers, mut digits) = block_headers(block, key_columns, columns)?;
    let (key_headers, value_headers) = headers.split_at(key_columns);
    let mut keys = Vec::with_capacity(rows);
    for _ in 0..rows {
        let mut part = |header: &ColumnHeader| {
            header
                .read(&mut digits)?
                .map(|value| value.whole)
                .ok_or(CompactError::Broken("a row without a key"))
        };
        let id = u64::try_from(part(&key_headers[0])?)
            .map_err(|_| CompactError::Broken("a negative id"))?;
        let suffix = match key_headers.get(1) {
            Some(header) => Some(part(header)?),
            None => None,
        };
        keys.push(RowKey { id, suffix });
    }
    let mut values = vec![None; rows * columns];
    for (column, header) in value_headers.iter().enumerate() {
        for row in 0..rows {
            values[row * columns + column] = header.read(&mut digits)?;
        }
    }
    Ok((keys, values))
}

impl CompactRows {
    /// Checks the lengths of every block and the number of rows, without reading the rows.
    fn check(&self) -> Result<(), CompactError> {
        let mut count = 0;
        for (section, key_columns) in [(&self.base, 1), (&self.variants, 2)] {
            if section.first.len() != section.blocks.len() {
                return Err(CompactError::Broken("the first keys"));
            }
            for block in &section.blocks {
                count += block_headers(block, key_columns, self.columns)?.0;
            }
        }
        if count == self.count {
            Ok(())
        } else {
            Err(CompactError::Broken("the number of rows"))
        }
    }

    /// Every row in the present form: the key and the text. The items go first, by id; then the variants, by the text of
    /// the key, as the present files have them.
    pub fn unpack(&self) -> Result<Vec<(String, String)>, CompactError> {
        self.check()?;
        let mut out = Vec::with_capacity(self.count);
        for (section, has_suffix) in [(&self.base, false), (&self.variants, true)] {
            let start = out.len();
            let mut last: Option<RowKey> = None;
            for (block, first) in section.blocks.iter().zip(&section.first) {
                let (keys, values) = unpack_block(block, has_suffix, self.columns)?;
                if keys.first().map(|key| key.first()) != Some(*first) {
                    return Err(CompactError::Broken("the first key of a block"));
                }
                for (key, row) in keys.iter().zip(values.chunks(self.columns)) {
                    if last.is_some_and(|last| last >= *key) {
                        return Err(CompactError::Broken("the order of the keys"));
                    }
                    last = Some(*key);
                    let name = match key.suffix {
                        Some(suffix) => format!("{}:{suffix}", key.id),
                        None => key.id.to_string(),
                    };
                    out.push((name, row_text(row)));
                }
            }
            if has_suffix {
                out[start..].sort_unstable();
            }
        }
        Ok(out)
    }
}

/// The present text of a row. The missing values at its end are left out.
fn row_text(row: &[Option<Decimal>]) -> String {
    let filled = row.iter().rposition(Option::is_some).map_or(0, |at| at + 1);
    let mut text = String::new();
    for (index, value) in row[..filled].iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        if let Some(value) = value {
            let _ = write!(text, "{value}");
        }
    }
    text
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Point {
    key: i64,
    /// The lowest, the typical and the listings.
    values: [Option<i64>; 3],
}

fn point_number(text: &str) -> Result<Decimal, Unfit> {
    Decimal::parse(text).ok_or(Unfit::Value)
}

fn point_whole(value: Decimal) -> Result<i64, Unfit> {
    if value.decimals > 0 || value.whole.abs() >= POINT_LIMIT {
        return Err(Unfit::Value);
    }
    Ok(value.whole)
}

/// The points of one present list, by key. The points that the addon does not read are left out.
fn read_points(list: &str) -> Result<Vec<Point>, Unfit> {
    let mut points = Vec::new();
    for text in list.split(';').filter(|text| !text.is_empty()) {
        let fields: Vec<&str> = text.split(',').collect();
        let [key, lowest, typical, listings] = fields[..] else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let price = |text: &str| -> Result<Option<i64>, Unfit> {
            if text.is_empty() {
                return Ok(None);
            }
            let value = point_number(text)?;
            if value.whole <= 0 {
                return Ok(None);
            }
            point_whole(value).map(Some)
        };
        let listings = if listings.is_empty() {
            None
        } else {
            Some(point_whole(point_number(listings)?)?)
        };
        let values = [price(lowest)?, price(typical)?, listings];
        if values.iter().all(Option::is_none) {
            continue;
        }
        let key = point_whole(point_number(key)?)?;
        if key < 0 {
            return Err(Unfit::Value);
        }
        points.push(Point { key, values });
    }
    points.sort_by_key(|point| point.key);
    if points.windows(2).any(|pair| pair[0].key == pair[1].key) {
        return Err(Unfit::DuplicateKey);
    }
    Ok(points)
}

fn push_free_number(out: &mut String, value: u64) {
    let mut rest = value;
    while rest >= HALF {
        push_digit(out, HALF + rest % HALF);
        rest /= HALF;
    }
    push_digit(out, rest);
}

fn push_points(out: &mut String, points: &[Point]) {
    push_free_number(out, points.len() as u64);
    let mut last_key = 0;
    let mut last = [0i64; 3];
    for point in points {
        let flags: u64 = (0..3)
            .filter(|field| point.values[*field].is_none())
            .map(|field| 1u64 << field)
            .sum();
        push_free_number(out, (point.key - last_key).unsigned_abs() * 8 + flags);
        last_key = point.key;
        for (value, last) in point.values.iter().zip(&mut last) {
            if let Some(value) = value {
                let step = value - *last;
                let sign = u64::from(step < 0);
                push_free_number(out, 2 * step.unsigned_abs() - sign);
                *last = *value;
            }
        }
    }
}

fn take_points(digits: &mut Digits<'_>) -> Result<Vec<Point>, CompactError> {
    let large = || CompactError::Broken("a number is too large");
    let count = digits.free_number()?;
    let mut points = Vec::new();
    let mut key = 0i64;
    let mut last = [0i64; 3];
    for _ in 0..count {
        let head = digits.free_number()?;
        let step = i64::try_from(head / 8).map_err(|_| large())?;
        key = key.checked_add(step).ok_or_else(large)?;
        let mut values = [None; 3];
        for (field, value) in values.iter_mut().enumerate() {
            if (head % 8) & (1 << field) == 0 {
                last[field] = last[field]
                    .checked_add(digits.signed_number()?)
                    .ok_or_else(large)?;
                *value = Some(last[field]);
            }
        }
        points.push(Point { key, values });
    }
    Ok(points)
}

fn read_history(text: &str) -> Result<(Vec<Point>, Vec<Point>), CompactError> {
    let mut digits = Digits {
        bytes: text.as_bytes(),
        at: 0,
    };
    let lists = (take_points(&mut digits)?, take_points(&mut digits)?);
    if digits.at != text.len() {
        return Err(CompactError::Broken(
            "a history text has more than its points",
        ));
    }
    Ok(lists)
}

/// Packs the present history text of one item (`<hourly>|<daily>`). A text without `|` is one the addon cannot read: it
/// becomes the empty text.
pub fn pack_history(text: &str) -> Result<String, Unfit> {
    let Some((hourly, daily)) = text.split_once('|') else {
        return Ok(String::new());
    };
    let lists = (read_points(hourly)?, read_points(daily)?);
    let mut out = String::with_capacity(text.len() / 2);
    push_points(&mut out, &lists.0);
    push_points(&mut out, &lists.1);
    if read_history(&out).as_ref() != Ok(&lists) {
        return Err(Unfit::ReadBack);
    }
    Ok(out)
}

/// The present history text of one packed item.
pub fn unpack_history(text: &str) -> Result<String, CompactError> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let (hourly, daily) = read_history(text)?;
    let mut out = String::with_capacity(text.len() * 2);
    for (index, list) in [hourly, daily].iter().enumerate() {
        if index > 0 {
            out.push('|');
        }
        for (at, point) in list.iter().enumerate() {
            if at > 0 {
                out.push(';');
            }
            let _ = write!(out, "{}", point.key);
            for value in point.values {
                out.push(',');
                if let Some(value) = value {
                    let _ = write!(out, "{value}");
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// The text of the files
// ---------------------------------------------------------------------------

/// A table that was packed: where it is (`items`, a house, `history`) and its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedTable {
    pub name: String,
    pub rows: usize,
}

/// A table that stays in the present form, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTable {
    pub name: String,
    pub reason: Unfit,
}

/// What [`compact_text`] made of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactedText {
    pub text: String,
    pub packed: Vec<PackedTable>,
    pub left_raw: Vec<RawTable>,
}

/// One part of a file: lines to keep, or a table of rows.
enum Part<'a> {
    Line(&'a str),
    Table {
        /// The line that opens the table, its lines and the line that closes it.
        open: &'a str,
        rows: &'a [&'a str],
        close: Option<&'a str>,
    },
}

fn bare(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

/// Cuts a file in lines and tables of rows. A table goes from its opening line to the first line with the same indent that
/// closes it.
fn parts<'a>(lines: &'a [&'a str], kind: TableKind) -> Vec<Part<'a>> {
    let header = match kind {
        TableKind::Prices => "data = {",
        TableKind::History => "items = {",
    };
    let mut out = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = bare(lines[at]);
        if line.trim_start() != header {
            out.push(Part::Line(lines[at]));
            at += 1;
            continue;
        }
        let indent = &line[..line.len() - header.len()];
        let end = lines[at + 1..]
            .iter()
            .position(|line| bare(line).strip_prefix(indent) == Some("},"))
            .map_or(lines.len(), |offset| at + 1 + offset);
        out.push(Part::Table {
            open: lines[at],
            rows: &lines[at + 1..end],
            close: lines.get(end).copied(),
        });
        at = end + 1;
    }
    out
}

fn is_compact_table(rows: &[&str]) -> bool {
    rows.first()
        .is_some_and(|line| line.trim_start().starts_with("compact = "))
}

/// The names of a `columns = { "a", "b" },` line, counted. `None` for another line.
fn column_count(line: &str) -> Option<usize> {
    let list = line
        .trim()
        .strip_prefix("columns = {")?
        .strip_suffix("},")?;
    Some(list.matches('"').count() / 2)
}

/// The key and the text of a row line: `[765] = "...",` or `["765:1204"] = "...",`.
fn row_line(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.trim().strip_prefix('[')?.split_once("] = ")?;
    let key = match key.strip_prefix('"') {
        Some(key) => key.strip_suffix('"')?,
        None => key,
    };
    let value = value.strip_prefix('"')?.strip_suffix("\",")?;
    // An escape or a quote inside the text is never in a table of numbers.
    if value.contains(['"', '\\']) {
        return None;
    }
    Some((key, value))
}

/// The name that a line opens: `horde = {`.
fn opened_name(line: &str) -> Option<&str> {
    line.trim().strip_suffix(" = {")
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

fn write_section(out: &mut String, indent: &str, name: &str, section: &CompactSection) {
    let first: Vec<String> = section.first.iter().map(u64::to_string).collect();
    let _ = writeln!(
        out,
        "{indent}  {name} = {{ first = {{ {} }}, blocks = {{",
        first.join(", ")
    );
    for block in &section.blocks {
        let _ = writeln!(out, "{indent}    \"{block}\",");
    }
    let _ = writeln!(out, "{indent}  }} }},");
}

fn pack_price_table(rows: &[&str], columns: usize, indent: &str) -> Result<(String, usize), Unfit> {
    let rows: Vec<(&str, &str)> = rows
        .iter()
        .map(|line| row_line(line).ok_or(Unfit::Layout))
        .collect::<Result<_, _>>()?;
    let packed = pack_rows(&rows, columns)?;
    let mut out = String::new();
    let _ = writeln!(out, "{indent}  compact = {COMPACT_FORMAT},");
    let _ = writeln!(out, "{indent}  count = {},", packed.count);
    let _ = writeln!(out, "{indent}  columns = {},", packed.columns);
    write_section(&mut out, indent, "base", &packed.base);
    write_section(&mut out, indent, "variants", &packed.variants);
    Ok((out, packed.count))
}

fn pack_history_table(rows: &[&str], indent: &str) -> Result<(String, usize), Unfit> {
    let mut items = Vec::with_capacity(rows.len());
    for line in rows {
        let (key, text) = row_line(line).ok_or(Unfit::Layout)?;
        items.push((plain_number(key).ok_or(Unfit::Key)?, pack_history(text)?));
    }
    items.sort_unstable_by_key(|(id, _)| *id);
    if items.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(Unfit::DuplicateKey);
    }
    let mut out = String::new();
    let _ = writeln!(out, "{indent}  compact = {COMPACT_FORMAT},");
    let _ = writeln!(out, "{indent}  count = {},", items.len());
    let _ = writeln!(out, "{indent}  points = {{");
    for (id, text) in &items {
        let _ = writeln!(out, "{indent}    [{id}] = \"{text}\",");
    }
    let _ = writeln!(out, "{indent}  }},");
    Ok((out, items.len()))
}

/// The compact form of a file: each table of rows packed, every other line as it is. A table that does not fit stays as it
/// is, as does one that is already compact. The same text always gives the same bytes.
pub fn compact_text(text: &str, kind: TableKind) -> CompactedText {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut result = CompactedText {
        text: String::with_capacity(text.len() / 2),
        packed: Vec::new(),
        left_raw: Vec::new(),
    };
    let mut name = "";
    let mut columns = 0;
    let mut packed_flag: Option<std::ops::Range<usize>> = None;
    for part in parts(&lines, kind) {
        match part {
            Part::Line(line) => {
                if let Some(opened) = opened_name(line) {
                    name = opened;
                    columns = 0;
                    packed_flag = None;
                } else if let Some(count) = column_count(line) {
                    columns = count;
                }
                let start = result.text.len();
                result.text.push_str(line);
                if line.trim() == "packed = true," {
                    packed_flag = Some(start..result.text.len());
                }
            }
            Part::Table { open, rows, close } => {
                let indent = indent_of(bare(open));
                let done = if is_compact_table(rows) {
                    None
                } else if close.is_none() {
                    Some(Err(Unfit::Layout))
                } else if kind == TableKind::History {
                    Some(pack_history_table(rows, indent))
                } else {
                    Some(pack_price_table(rows, columns, indent))
                };
                let table = match kind {
                    TableKind::History => "history",
                    TableKind::Prices => name,
                };
                match done {
                    Some(Ok((body, count))) => {
                        if let Some(range) = packed_flag.take() {
                            result.text.replace_range(range, "");
                        }
                        result.text.push_str(open);
                        result.text.push_str(&body);
                        result.packed.push(PackedTable {
                            name: table.to_owned(),
                            rows: count,
                        });
                    }
                    other => {
                        if let Some(Err(reason)) = other {
                            result.left_raw.push(RawTable {
                                name: table.to_owned(),
                                reason,
                            });
                        }
                        result.text.push_str(open);
                        for line in rows {
                            result.text.push_str(line);
                        }
                    }
                }
                result.text.push_str(close.unwrap_or_default());
            }
        }
    }
    result
}

/// The number of a `name = 12,` line.
fn number_line(line: Option<&&str>, name: &'static str) -> Result<u64, CompactError> {
    line.and_then(|line| line.trim().strip_prefix(name)?.strip_prefix(" = "))
        .and_then(|value| value.strip_suffix(',')?.parse().ok())
        .ok_or(CompactError::Broken(name))
}

fn check_format(rows: &[&str]) -> Result<(), CompactError> {
    match number_line(rows.first(), "compact") {
        Ok(COMPACT_FORMAT) => Ok(()),
        _ => Err(CompactError::Form),
    }
}

/// Reads one section and returns the lines after it.
fn read_section<'a>(
    rows: &'a [&'a str],
    name: &'static str,
) -> Result<(CompactSection, &'a [&'a str]), CompactError> {
    let broken = CompactError::Broken(name);
    let (open, rest) = rows.split_first().ok_or(broken)?;
    let list = open
        .trim()
        .strip_prefix(name)
        .and_then(|line| line.strip_prefix(" = { first = {"))
        .and_then(|line| line.strip_suffix("}, blocks = {"))
        .ok_or(broken)?;
    let first = list
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(|key| key.parse().map_err(|_| broken))
        .collect::<Result<Vec<u64>, _>>()?;
    let end = rest
        .iter()
        .position(|line| line.trim() == "} },")
        .ok_or(broken)?;
    let blocks = rest[..end]
        .iter()
        .map(|line| {
            line.trim()
                .strip_prefix('"')
                .and_then(|line| line.strip_suffix("\","))
                .map(str::to_owned)
                .ok_or(broken)
        })
        .collect::<Result<Vec<String>, _>>()?;
    Ok((CompactSection { first, blocks }, &rest[end + 1..]))
}

/// Reads a compact table of price rows and checks its lengths and its number of rows.
fn read_price_table(rows: &[&str], columns: usize) -> Result<CompactRows, CompactError> {
    check_format(rows)?;
    let count = number_line(rows.get(1), "count")? as usize;
    let declared = number_line(rows.get(2), "columns")? as usize;
    if declared != columns {
        return Err(CompactError::Broken("the number of columns"));
    }
    let (base, rest) = read_section(rows.get(3..).unwrap_or_default(), "base")?;
    let (variants, rest) = read_section(rest, "variants")?;
    if !rest.is_empty() {
        return Err(CompactError::Broken("lines after the rows"));
    }
    let table = CompactRows {
        count,
        columns,
        base,
        variants,
    };
    table.check()?;
    Ok(table)
}

fn read_history_table<'a>(rows: &'a [&'a str]) -> Result<Vec<(u64, &'a str)>, CompactError> {
    check_format(rows)?;
    let count = number_line(rows.get(1), "count")? as usize;
    let [open, items @ .., close] = rows.get(2..).unwrap_or_default() else {
        return Err(CompactError::Broken("points"));
    };
    if open.trim() != "points = {" || close.trim() != "}," || items.len() != count {
        return Err(CompactError::Broken("points"));
    }
    items
        .iter()
        .map(|line| {
            let (key, text) = row_line(line).ok_or(CompactError::Broken("an item"))?;
            Ok((
                plain_number(key).ok_or(CompactError::Broken("an item"))?,
                text,
            ))
        })
        .collect()
}

/// Whether a text has a table in the compact form. A digit is never a space, so the words cannot be inside a packed text.
pub fn has_compact_table(text: &str) -> bool {
    text.contains("compact = ")
}

/// Whether a text has a table of rows in the present form.
pub fn has_raw_table(text: &str, kind: TableKind) -> bool {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    parts(&lines, kind)
        .iter()
        .any(|part| matches!(part, Part::Table { rows, .. } if !is_compact_table(rows)))
}

/// How many rows the compact tables of a text have. An error when one of them cannot be read.
pub fn compact_row_count(text: &str, kind: TableKind) -> Result<usize, CompactError> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut columns = 0;
    let mut count = 0;
    for part in parts(&lines, kind) {
        match part {
            Part::Line(line) => columns = column_count(line).unwrap_or(columns),
            Part::Table { rows, close, .. } if is_compact_table(rows) => {
                if close.is_none() {
                    return Err(CompactError::Broken("a table without an end"));
                }
                count += match kind {
                    TableKind::Prices => read_price_table(rows, columns)?.count,
                    TableKind::History => read_history_table(rows)?.len(),
                };
            }
            Part::Table { .. } => {}
        }
    }
    Ok(count)
}

/// The present form of a file: each compact table as rows of text. A text without a compact table comes back as it is. The
/// values are the same; a number is written in its shortest form (`3`, not `3.0`).
pub fn expand_text(text: &str, kind: TableKind) -> Result<Cow<'_, str>, CompactError> {
    if !has_compact_table(text) {
        return Ok(Cow::Borrowed(text));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len() * 4);
    let mut columns: Option<(usize, usize)> = None;
    for part in parts(&lines, kind) {
        let (open, rows, close) = match part {
            Part::Line(line) => {
                if let Some(count) = column_count(line) {
                    columns = Some((count, out.len()));
                }
                out.push_str(line);
                continue;
            }
            Part::Table { open, rows, close } => (open, rows, close),
        };
        if !is_compact_table(rows) {
            out.push_str(open);
            for line in rows {
                out.push_str(line);
            }
            out.push_str(close.unwrap_or_default());
            continue;
        }
        let close = close.ok_or(CompactError::Broken("a table without an end"))?;
        let indent = indent_of(bare(open));
        match kind {
            TableKind::Prices => {
                let (count, at) = columns.take().ok_or(CompactError::Broken("columns"))?;
                let table = read_price_table(rows, count)?;
                out.insert_str(at, &format!("{indent}packed = true,\n"));
                out.push_str(open);
                for (key, row) in table.unpack()? {
                    let _ = if key.contains(':') {
                        writeln!(out, "{indent}  [\"{key}\"] = \"{row}\",")
                    } else {
                        writeln!(out, "{indent}  [{key}] = \"{row}\",")
                    };
                }
            }
            TableKind::History => {
                out.push_str(open);
                for (id, text) in read_history_table(rows)? {
                    let _ = writeln!(out, "{indent}  [{id}] = \"{}\",", unpack_history(text)?);
                }
            }
        }
        out.push_str(close);
    }
    Ok(Cow::Owned(out))
}

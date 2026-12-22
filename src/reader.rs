//! Bounded batch text reads. Positions count Unicode scalar values from 1.
//! All newline styles are presented as LF; versions describe the original bytes.
use crate::{
    codec,
    fsroot::{Kind, Root},
};
use memchr::memchr2_iter;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

pub(crate) const COMPACT_LEGEND: &str =
    "#N refers to files entry N. Merge next into that entry, keeping its path, encoding and end.\n";

fn one() -> usize {
    1
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    path: String,
    #[serde(default = "one")]
    start: usize,
    end: Option<usize>,
    #[serde(default = "one")]
    column: usize,
    encoding: Option<String>,
    rev: Option<String>,
}

fn parse_range(value: &Value) -> Result<Range, String> {
    let path = value
        .as_str()
        .or_else(|| value.get("path").and_then(Value::as_str))
        .ok_or("invalid file entry")?;
    // Check the shared path limits before copying any client strings.
    crate::fsroot::check_path(path)?;
    // An omitted option uses the default. An explicit null must not silently
    // remove a range, encoding, or revision constraint.
    if value.get("rev").is_some_and(Value::is_null) {
        return Err("invalid revision".into());
    }
    if value.get("encoding").is_some_and(Value::is_null) {
        return Err("unsupported encoding".into());
    }
    if value.get("end").is_some_and(Value::is_null) {
        return Err("invalid file entry".into());
    }
    if value
        .get("encoding")
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() > 32)
    {
        return Err("unsupported encoding".into());
    }
    if value.get("rev").and_then(Value::as_str).is_some_and(|s| {
        s.len() != 16
            || !s
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }) {
        return Err("invalid revision".into());
    }
    if let Some(path) = value.as_str() {
        return Ok(Range {
            path: path.into(),
            start: 1,
            end: None,
            column: 1,
            encoding: None,
            rev: None,
        });
    }
    if !value.as_object().is_some_and(|o| o.len() <= 6) {
        return Err("invalid file entry".into());
    }
    Range::deserialize(value).map_err(|_| "invalid file entry".into())
}

fn parse_args(args: &Value, cap: usize) -> Result<(&[Value], bool, usize), String> {
    let obj = args.as_object().ok_or("invalid read arguments")?;
    if obj.len() > 3
        || obj
            .keys()
            .any(|k| !matches!(k.as_str(), "files" | "numbers" | "budget"))
    {
        return Err("invalid read arguments".into());
    }
    let files = obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or("invalid files")?;
    if files.is_empty() {
        return Err("files must be nonempty".into());
    }
    let numbers = match obj.get("numbers") {
        Some(v) => v.as_bool().ok_or("invalid numbers")?,
        None => false,
    };
    let budget = match obj.get("budget") {
        Some(v) => v
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or("invalid budget")?
            .min(cap as u64) as usize,
        None => cap,
    };
    Ok((files, numbers, budget))
}

struct Selection {
    text: String,
    eof: Option<usize>,
    measured: Option<usize>,
}

// Large files are scanned once for all requested UTF-8 ranges. Only the
// requested text and a fixed-size decoding buffer are retained.
struct ScanRange<'a> {
    range: &'a Range,
    cap: usize,
    text: String,
    count: usize,
    measured: usize,
    prefix: bool,
    found: bool,
    done: bool,
    error: Option<String>,
}

fn scan_large(
    mut file: std::fs::File,
    ranges: &[&Range],
    caps: &[usize],
    measure: Option<bool>,
    cancel: &AtomicBool,
) -> Result<Vec<Result<Selection, String>>, String> {
    let mut states: Vec<_> = ranges
        .iter()
        .zip(caps)
        .map(|(&range, &cap)| ScanRange {
            range,
            cap,
            text: String::new(),
            count: 0,
            measured: 0,
            prefix: true,
            found: false,
            done: false,
            error: None,
        })
        .collect();
    let mut buf = vec![0u8; 64 * 1024 + 3];
    // A large file has at least three bytes unless it changed after opening.
    file.read_exact(&mut buf[..3])
        .map_err(|e| format!("cannot read file: {:?}", e.kind()))?;
    let mut pending = if buf[..3] == *b"\xef\xbb\xbf" {
        0
    } else {
        if buf.starts_with(b"\xff\xfe") || buf.starts_with(b"\xfe\xff") {
            return Err("large files support UTF-8 only".into());
        }
        3
    };
    let (mut line, mut column) = (1usize, 1usize);
    let mut active = states.len();
    let mut after_cr = false;
    let mut last_newline = false;
    loop {
        codec::check(cancel)?;
        let n = file
            .read(&mut buf[pending..])
            .map_err(|e| format!("cannot read file: {:?}", e.kind()))?;
        let len = pending + n;
        let (valid, invalid) = match std::str::from_utf8(&buf[..len]) {
            Ok(_) => (len, false),
            Err(e) => (e.valid_up_to(), e.error_len().is_some() || n == 0),
        };
        let text = std::str::from_utf8(&buf[..valid]).map_err(|_| "invalid UTF-8")?;
        for c in text.chars() {
            if after_cr && c == '\n' {
                after_cr = false;
                continue;
            }
            after_cr = c == '\r';
            let c = if after_cr { '\n' } else { c };
            if matches!(c as u32, 0..=8 | 11 | 14..=31) {
                return Err("binary file".into());
            }
            last_newline = c == '\n';
            for state in &mut states {
                if state.done || line < state.range.start {
                    continue;
                }
                state.found = true;
                if line == state.range.start && column < state.range.column {
                    if c == '\n' {
                        state.error = Some("column past end of line".into());
                        state.done = true;
                        active -= 1;
                    }
                    continue;
                }
                if let Some(numbers) = measure {
                    state.measured = state.measured.saturating_add(1);
                    if numbers && state.prefix {
                        state.measured = state.measured.saturating_add(line.ilog10() as usize + 2);
                    }
                    state.prefix = c == '\n';
                } else {
                    state.text.push(c);
                }
                state.count += 1;
                if state.count == state.cap || c == '\n' && state.range.end == Some(line) {
                    state.done = true;
                    active -= 1;
                }
            }
            if c == '\n' {
                line = line.saturating_add(1);
                column = 1;
            } else {
                column = column.saturating_add(1);
            }
            if active == 0 {
                break;
            }
        }
        if active == 0 {
            break;
        }
        if invalid {
            return Err("invalid text encoding; large files support UTF-8 only".into());
        }
        if n == 0 {
            let total = if line == 1 && column == 1 {
                0
            } else if last_newline {
                line - 1
            } else {
                line
            };
            for state in &mut states {
                if state.found
                    && !last_newline
                    && line == state.range.start
                    && state.range.column > column
                {
                    state.error = Some("column past end of line".into());
                }
                if !state.found {
                    state.text.clear();
                    state.error = None;
                }
            }
            return Ok(states
                .into_iter()
                .map(|s| {
                    if let Some(e) = s.error {
                        Err(e)
                    } else {
                        Ok(Selection {
                            text: s.text,
                            eof: if s.found { None } else { Some(total) },
                            measured: measure.map(|_| s.measured),
                        })
                    }
                })
                .collect());
        }
        pending = len - valid;
        buf.copy_within(valid..len, 0);
    }
    Ok(states
        .into_iter()
        .map(|s| match s.error {
            Some(e) => Err(e),
            None => Ok(Selection {
                text: s.text,
                eof: None,
                measured: measure.map(|_| s.measured),
            }),
        })
        .collect())
}

struct ResultItem {
    label: String,
    rev: Option<String>,
    value: Result<Selection, String>,
}

fn failure(label: String, error: String) -> ResultItem {
    ResultItem {
        label,
        rev: None,
        value: Err(error),
    }
}

// Group indices are produced from the same ranges vector. A missing range
// indicates an internal bookkeeping error, never a malformed client request.
fn range_at(ranges: &[Option<Range>], index: usize) -> Result<&Range, String> {
    ranges
        .get(index)
        .and_then(Option::as_ref)
        .ok_or_else(|| "internal read state error".into())
}

enum ReadData {
    Small(Vec<u8>),
    Large(std::fs::File),
}

fn read_bytes(root: &Root, path: &Path, cancel: &AtomicBool) -> Result<ReadData, String> {
    codec::check(cancel)?;
    // The resolved path is opened once per group. Verify the live handle is
    // still within its canonical authorized scope before reading any bytes.
    let mut f = root.open_read(path, path)?;
    let metadata = f
        .metadata()
        .map_err(|e| format!("cannot inspect file: {:?}", e.kind()))?;
    if metadata.len() > codec::MAX_BYTES as u64 {
        return Ok(ReadData::Large(f));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut block = [0u8; 64 * 1024];
    loop {
        codec::check(cancel)?;
        let n = f
            .read(&mut block)
            .map_err(|e| format!("cannot read file: {:?}", e.kind()))?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > codec::MAX_BYTES {
            return Err(
                "file exceeds 16 MiB; use grep for matching lines in large UTF-8 logs".into(),
            );
        }
        bytes.extend_from_slice(&block[..n]);
    }
    Ok(ReadData::Small(bytes))
}

/// Locate only requested lines, avoiding an index proportional to the line count.
/// Once every start is found, the returned bound need only cover those starts.
/// The exact line count is needed only when a requested start is beyond EOF.
fn locate(
    text: &str,
    wanted: &BTreeSet<usize>,
    cancel: &AtomicBool,
) -> Result<(BTreeMap<usize, usize>, usize), String> {
    let mut positions = BTreeMap::new();
    if !text.is_empty() && wanted.contains(&1) {
        positions.insert(1, 0);
    }
    if positions.len() == wanted.len() && !positions.is_empty() {
        return Ok((positions, 1));
    }
    let bytes = text.as_bytes();
    let mut line = 1usize;
    let mut next = 0usize;
    let mut count = 0usize;
    for i in memchr2_iter(b'\r', b'\n', bytes) {
        if i < next {
            continue;
        }
        count += 1;
        if count.is_multiple_of(4096) {
            codec::check(cancel)?;
        }
        next = i + 1;
        if bytes[i] == b'\r' && bytes.get(next) == Some(&b'\n') {
            next += 1;
        }
        line += 1;
        if next < bytes.len() && wanted.contains(&line) {
            positions.insert(line, next);
            if positions.len() == wanted.len() {
                return Ok((positions, line));
            }
        }
    }
    let total = count + usize::from(!bytes.is_empty() && next < bytes.len());
    Ok((positions, total))
}

fn char_prefix(text: &str, n: usize) -> &str {
    let end = text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    &text[..end]
}

fn select(
    text: &str,
    range: &Range,
    positions: &BTreeMap<usize, usize>,
    total: usize,
    cap: usize,
    cancel: &AtomicBool,
) -> Result<Selection, String> {
    if range.start > total {
        return Ok(Selection {
            text: String::new(),
            eof: Some(total),
            measured: None,
        });
    }
    let mut offset = *positions
        .get(&range.start)
        .ok_or("line position unavailable")?;
    let mut line = range.start;
    let mut remaining = cap;
    let mut output = String::new();
    while offset < text.len() && remaining > 0 && range.end.is_none_or(|end| line <= end) {
        codec::check(cancel)?;
        let rest = &text[offset..];
        let stop = memchr::memchr2(b'\r', b'\n', rest.as_bytes()).unwrap_or(rest.len());
        let mut segment = &rest[..stop];
        if line == range.start && range.column > 1 {
            let skip = range.column - 1;
            let index = segment.char_indices().nth(skip).map(|(i, _)| i);
            match index {
                Some(i) => segment = &segment[i..],
                None if segment.chars().count() == skip => segment = "",
                None => return Err("column past end of line".into()),
            }
        }
        let piece = char_prefix(segment, remaining);
        output.push_str(piece);
        let used = piece.chars().count();
        remaining -= used;
        if piece.len() < segment.len() || remaining == 0 {
            break;
        }
        if stop == rest.len() {
            break;
        }
        output.push('\n');
        remaining -= 1;
        let mut step = stop + 1;
        if rest.as_bytes()[stop] == b'\r' && rest.as_bytes().get(step) == Some(&b'\n') {
            step += 1;
        }
        offset += step;
        line += 1;
    }
    Ok(Selection {
        text: output,
        eof: None,
        measured: None,
    })
}

fn demand(text: &str, start: usize, numbers: bool) -> usize {
    let mut size = text.chars().count();
    if !numbers || text.is_empty() {
        return size;
    }
    let count = text.bytes().filter(|&b| b == b'\n').count() + usize::from(!text.ends_with('\n'));
    for n in 0..count {
        size = size.saturating_add(start.saturating_add(n).ilog10() as usize + 2);
    }
    size
}

fn allocate(demands: &[usize], mut budget: usize) -> Vec<usize> {
    let mut shares = vec![0; demands.len()];
    let mut active: Vec<usize> = (0..demands.len()).collect();
    while !active.is_empty() && budget > 0 {
        let share = budget / active.len();
        let extra = budget % active.len();
        let before = active.len();
        active.retain(|&i| {
            if demands[i] <= share {
                shares[i] = demands[i];
                budget -= shares[i];
                false
            } else {
                true
            }
        });
        if active.len() == before {
            for (n, &i) in active.iter().enumerate() {
                shares[i] = share + usize::from(n < extra);
            }
            break;
        }
    }
    shares
}

fn render(
    text: &str,
    range: &Range,
    budget: usize,
    numbers: bool,
    byte_limit: usize,
    line_limit: usize,
) -> (String, usize, usize, bool) {
    let mut output = String::new();
    let info = walk_render(
        text,
        range,
        budget,
        numbers,
        byte_limit,
        line_limit,
        Some(&mut output),
    );
    (output, info.line, info.col, info.complete)
}

struct RenderInfo {
    bytes: usize,
    first: usize,
    line: usize,
    col: usize,
    max_col: usize,
    complete: bool,
}

fn walk_render(
    text: &str,
    range: &Range,
    budget: usize,
    numbers: bool,
    byte_limit: usize,
    line_limit: usize,
    mut output: Option<&mut String>,
) -> RenderInfo {
    let (mut line, mut col) = (range.start, range.column);
    let mut used = 0;
    let mut line_bytes = 0;
    let mut bytes = 0;
    let mut first = 0;
    let mut max_col = col;
    let mut chars = text.chars().peekable();
    let mut prefix = true;
    while let Some(&c) = chars.peek() {
        // Limit a single logical line independently of the batch budget.
        // Newlines and generated line numbers do not count as line content.
        if c != '\n' && line_bytes + c.len_utf8() > line_limit {
            break;
        }
        let prefix_len = if numbers && prefix {
            line.ilog10() as usize + 2
        } else {
            0
        };
        // A nonempty range must advance even when its share cannot hold
        // the first scalar and its optional line number.
        if used + prefix_len + 1 > budget && bytes != 0 {
            break;
        }
        let size = prefix_len + c.len_utf8();
        if bytes + size > byte_limit {
            break;
        }
        if bytes == 0 {
            first = size;
        }
        if let Some(out) = output.as_deref_mut() {
            if prefix_len != 0 {
                use std::fmt::Write;
                write!(out, "{line}\t").expect("writing to a string");
            }
            out.push(c);
        }
        bytes += size;
        used += prefix_len + 1;
        chars.next();
        if c == '\n' {
            line += 1;
            col = 1;
            line_bytes = 0;
            prefix = true;
        } else {
            col += 1;
            max_col = max_col.max(col);
            line_bytes += c.len_utf8();
            prefix = false;
        }
    }
    RenderInfo {
        bytes,
        first,
        line,
        col,
        max_col,
        complete: chars.peek().is_none(),
    }
}

fn heading_version(item: &ResultItem, index: usize, compact: bool) -> (String, String) {
    let heading = if compact {
        format!("#{}", index + 1)
    } else {
        serde_json::to_string(&item.label).expect("string serialization")
    };
    let version = item
        .rev
        .as_ref()
        .map_or_else(|| "readonly".to_string(), |r| format!("rev={r}"));
    (heading, version)
}

fn complete_header(item: &ResultItem, index: usize, compact: bool) -> String {
    let (heading, version) = heading_version(item, index, compact);
    format!("{heading} {version} complete\n")
}

fn next_header(
    item: &ResultItem,
    range: &Range,
    index: usize,
    line: usize,
    col: usize,
    compact: bool,
) -> String {
    let (heading, version) = heading_version(item, index, compact);
    let mut next = serde_json::json!({"start": line, "column": col});
    if !compact {
        next["path"] = item.label.clone().into();
        if let Some(enc) = &range.encoding {
            next["encoding"] = enc.clone().into();
        }
        if let Some(end) = range.end {
            next["end"] = end.into();
        }
    }
    format!("{heading} {version} next={next}\n")
}

fn short_error(error: &str) -> String {
    if error.len() <= 256 {
        return error.to_string();
    }
    let end = error
        .char_indices()
        .take_while(|(i, c)| i + c.len_utf8() <= 256)
        .last()
        .map_or(0, |(i, c)| i + c.len_utf8());
    format!("{}…", &error[..end])
}

struct ItemFormat {
    share: usize,
    numbers: bool,
    byte_limit: usize,
    compact: bool,
    line_limit: usize,
}

fn format_item(
    item: &ResultItem,
    range: Option<&Range>,
    index: usize,
    format: ItemFormat,
    metadata: Option<(&str, &mut Vec<Value>)>,
) -> Result<String, String> {
    let ItemFormat {
        share,
        numbers,
        byte_limit,
        compact,
        line_limit,
    } = format;
    let (path, meta) = match metadata {
        Some((path, meta)) => (Some(path), Some(meta)),
        None => (None, None),
    };
    let metadata_only = meta.is_some();
    let mut info = path.map(|p| serde_json::json!({"path":p,"complete":false}));
    if let Some(ref mut m) = info {
        if let Some(rev) = &item.rev {
            m["rev"] = rev.clone().into();
        } else if item.value.is_ok() {
            m["readonly"] = true.into();
        }
    }
    let (heading, version) = heading_version(item, index, compact);
    let formatted = match &item.value {
        Err(e) => {
            if let Some(ref mut m) = info {
                m["error"] = e.clone().into();
            }
            format!(
                "{heading} ERROR {}",
                if compact { short_error(e) } else { e.clone() }
            )
        }
        Ok(s) => {
            if let Some(total) = s.eof {
                if let (Some(m), Some(out)) = (info.as_mut(), meta) {
                    m["complete"] = true.into();
                    m["eof"] = total.into();
                    out.push(m.clone());
                }
                return Ok(format!("{heading} {version} EOF (lines={total})"));
            }
            let r = range.ok_or("internal read state error")?;
            let (body, line, col, complete) = if metadata_only {
                let info = walk_render(&s.text, r, share, numbers, byte_limit, line_limit, None);
                (String::new(), info.line, info.col, info.complete)
            } else {
                render(&s.text, r, share, numbers, byte_limit, line_limit)
            };
            if complete {
                if let Some(ref mut m) = info {
                    m["complete"] = true.into();
                }
                if metadata_only {
                    String::new()
                } else {
                    format!("{}{body}", complete_header(item, index, compact))
                }
            } else {
                if let Some(ref mut m) = info {
                    let mut next = serde_json::json!({"path":path, "start":line, "column":col});
                    if let Some(enc) = &r.encoding {
                        next["encoding"] = enc.clone().into();
                    }
                    if let Some(end) = r.end {
                        next["end"] = end.into();
                    }
                    if let Some(rev) = &item.rev {
                        next["rev"] = rev.clone().into();
                    }
                    m["next"] = next;
                }
                if metadata_only {
                    String::new()
                } else {
                    format!("{}{body}", next_header(item, r, index, line, col, compact))
                }
            }
        }
    };
    if let (Some(m), Some(out)) = (info, meta) {
        out.push(m);
    }
    Ok(formatted)
}

pub fn read(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    read_with(root, args, cancel, codec::REPLY_BYTES, None).map_err(|e| {
        if e == "reply metadata exceeds limit" {
            "read batch exceeds reply limit; split files into smaller batches".into()
        } else {
            e
        }
    })
}

pub fn read_with(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    meta: Option<&mut Vec<Value>>,
) -> Result<String, String> {
    read_batch(root, args, cancel, cap, meta, false)
}

/// Read for a caller that can only use the result when every range succeeds.
pub fn read_private(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    meta: Option<&mut Vec<Value>>,
) -> Result<String, String> {
    read_batch(root, args, cancel, cap, meta, true)
}

fn read_batch(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    meta: Option<&mut Vec<Value>>,
    private: bool,
) -> Result<String, String> {
    let (files, _, budget) = parse_args(args, cap)?;
    check_minimum(files.len(), cap, private)?;
    // Ordinary batches are read once. Measure first only when retaining the
    // worst-case Unicode selections could exceed the snapshot memory bound.
    if needs_measurement(files.len(), budget) {
        let mut demands = Vec::with_capacity(files.len());
        read_impl(
            root,
            args,
            cancel,
            cap,
            None,
            None,
            ReadMode::Measure(&mut demands),
        )?;
        let shares = allocate(&demands, budget);
        return read_impl(
            root,
            args,
            cancel,
            cap,
            meta,
            Some(&shares),
            if private {
                ReadMode::Private
            } else {
                ReadMode::Normal
            },
        );
    }
    read_impl(
        root,
        args,
        cancel,
        cap,
        meta,
        None,
        if private {
            ReadMode::Private
        } else {
            ReadMode::Normal
        },
    )
}

fn check_minimum(count: usize, cap: usize, private: bool) -> Result<(), String> {
    // Even the shortest indexed error receipt needs this much space. Reject
    // impossible batches before allocating per-entry state or opening files.
    let shortest = if private {
        "#1 x\n".len()
    } else {
        "#1 ERROR \n".len()
    };
    let minimum = count
        .checked_mul(shortest)
        .ok_or("reply metadata exceeds limit")?
        .saturating_sub(1);
    if minimum > cap {
        return Err("reply metadata exceeds limit".into());
    }
    Ok(())
}

fn needs_measurement(count: usize, budget: usize) -> bool {
    count > 1
        && budget
            .saturating_add(2)
            .saturating_mul(count)
            .saturating_mul(4)
            > codec::MAX_BYTES
}

// A private response may need several smaller renderings to fit its JSON
// envelope. Retain only this request's selections, and only while shrinking.
pub(crate) struct PrivateBatch<'a> {
    root: &'a Root,
    args: &'a Value,
    loaded: Loaded,
    cap: usize,
}

impl<'a> PrivateBatch<'a> {
    pub(crate) fn load(
        root: &'a Root,
        args: &'a Value,
        cancel: &AtomicBool,
        cap: usize,
    ) -> Result<Option<Self>, String> {
        let (files, _, budget) = parse_args(args, cap)?;
        check_minimum(files.len(), cap, true)?;
        // Explicit budgets and large batches retain the ordinary read path.
        if args.get("budget").is_some() || needs_measurement(files.len(), budget) {
            return Ok(None);
        }
        let loaded = load_items(root, args, cancel, cap, None, false)?;
        Ok(Some(Self {
            root,
            args,
            loaded,
            cap,
        }))
    }

    pub(crate) fn render(
        &mut self,
        cap: usize,
        cancel: &AtomicBool,
        meta: &mut Vec<Value>,
    ) -> Result<String, String> {
        codec::check(cancel)?;
        if cap > self.cap {
            return Err("read budget cannot increase".into());
        }
        check_minimum(self.loaded.items.len(), cap, true)?;
        if cap < self.cap {
            // Streaming validation can encounter an error beyond a smaller
            // selection's end. Re-scan only when the requested cap changes.
            if self.loaded.streaming {
                return read_private(self.root, self.args, cancel, cap, Some(meta));
            }
            let limit = cap.saturating_add(2);
            for item in &mut self.loaded.items {
                if let Ok(selection) = &mut item.value {
                    let len = char_prefix(&selection.text, limit).len();
                    selection.text.truncate(len);
                }
            }
            self.cap = cap;
        }
        render_items(
            self.args,
            cancel,
            cap,
            Some(meta),
            None,
            ReadMode::Private,
            &self.loaded,
        )
    }
}

enum ReadMode<'a> {
    Normal,
    Private,
    Measure(&'a mut Vec<usize>),
}

struct Loaded {
    ranges: Vec<Option<Range>>,
    items: Vec<ResultItem>,
    streaming: bool,
}

fn read_impl(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    meta: Option<&mut Vec<Value>>,
    shares_override: Option<&[usize]>,
    mode: ReadMode<'_>,
) -> Result<String, String> {
    let measuring = matches!(mode, ReadMode::Measure(_));
    let loaded = load_items(root, args, cancel, cap, shares_override, measuring)?;
    render_items(args, cancel, cap, meta, shares_override, mode, &loaded)
}

fn load_items(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    shares_override: Option<&[usize]>,
    measuring: bool,
) -> Result<Loaded, String> {
    let (files, numbers, budget) = parse_args(args, cap)?;
    let selection_cap = |i: usize| {
        shares_override
            .map_or(budget, |shares| shares[i])
            .saturating_add(2)
    };
    let mut streaming = false;
    let mut ranges: Vec<Option<Range>> = Vec::new();
    let mut results: Vec<Option<ResultItem>> = Vec::new();
    let mut paths: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    for value in files {
        codec::check(cancel)?;
        let label = value
            .as_str()
            .or_else(|| value.get("path").and_then(Value::as_str))
            .unwrap_or("?")
            .chars()
            .take(300)
            .collect::<String>();
        let range = match parse_range(value) {
            Ok(r) => r,
            Err(e) => {
                ranges.push(None);
                results.push(Some(failure(label, e)));
                continue;
            }
        };
        let index = ranges.len();
        if range.start == 0 || range.column == 0 || range.end.is_some_and(|n| n < range.start) {
            ranges.push(None);
            results.push(Some(failure(label, "invalid range".into())));
            continue;
        }
        let path = resolved
            .entry(range.path.clone())
            .or_insert_with(|| root.resolve(&range.path, Kind::File))
            .clone();
        match path {
            Ok(path) => {
                paths.entry(path).or_default().push(index);
                ranges.push(Some(range));
                results.push(None);
            }
            Err(e) => {
                ranges.push(None);
                results.push(Some(failure(label, e)));
            }
        }
    }
    for (path, indices) in paths {
        codec::check(cancel)?;
        let label = root.label(&path);
        let data = match read_bytes(root, &path, cancel) {
            Ok(b) => b,
            Err(e) => {
                codec::check(cancel)?;
                for i in indices {
                    results[i] = Some(failure(label.clone(), e.clone()));
                }
                continue;
            }
        };
        let bytes = match data {
            ReadData::Small(bytes) => bytes,
            ReadData::Large(file) => {
                streaming = true;
                let mut supported = Vec::new();
                for i in indices {
                    let r = range_at(&ranges, i)?;
                    if r.rev.is_some() {
                        results[i] = Some(failure(
                            label.clone(),
                            "revision unavailable for large file".into(),
                        ));
                    } else if r.encoding.as_deref().is_none_or(|e| {
                        e.eq_ignore_ascii_case("utf-8") || e.eq_ignore_ascii_case("utf8")
                    }) {
                        supported.push(i);
                    } else {
                        results[i] = Some(failure(
                            label.clone(),
                            "large files support UTF-8 only".into(),
                        ));
                    }
                }
                if !supported.is_empty() {
                    let wanted = supported
                        .iter()
                        .map(|&i| range_at(&ranges, i))
                        .collect::<Result<Vec<_>, _>>()?;
                    let caps: Vec<_> = supported.iter().map(|&i| selection_cap(i)).collect();
                    match scan_large(file, &wanted, &caps, measuring.then_some(numbers), cancel) {
                        Ok(values) => {
                            for (i, value) in supported.into_iter().zip(values) {
                                results[i] = Some(ResultItem {
                                    label: label.clone(),
                                    rev: None,
                                    value,
                                });
                            }
                        }
                        Err(e) => {
                            codec::check(cancel)?;
                            for i in supported {
                                results[i] = Some(failure(label.clone(), e.clone()));
                            }
                        }
                    }
                }
                continue;
            }
        };
        let rev = codec::revision(&bytes);
        let mut encodings: BTreeMap<Option<String>, Vec<usize>> = BTreeMap::new();
        for i in indices {
            let r = range_at(&ranges, i)?;
            if r.rev.as_ref().is_some_and(|expected| expected != &rev) {
                results[i] = Some(failure(label.clone(), "revision mismatch".into()));
            } else {
                encodings.entry(r.encoding.clone()).or_default().push(i);
            }
        }
        for (encoding, indices) in encodings {
            let decoded = codec::decode(&bytes, encoding.as_deref());
            let text = match decoded {
                Ok((text, _)) => text,
                Err(e) => {
                    for i in indices {
                        results[i] = Some(failure(label.clone(), e.clone()));
                    }
                    continue;
                }
            };
            let wanted = indices
                .iter()
                .map(|&i| range_at(&ranges, i).map(|r| r.start))
                .collect::<Result<BTreeSet<_>, _>>()?;
            let (positions, total) = locate(&text, &wanted, cancel)?;
            for i in indices {
                let r = range_at(&ranges, i)?;
                let value =
                    select(&text, r, &positions, total, selection_cap(i), cancel).map(|mut s| {
                        if measuring {
                            s.measured = Some(demand(&s.text, r.start, numbers));
                            s.text = String::new();
                        }
                        s
                    });
                codec::check(cancel)?;
                results[i] = Some(ResultItem {
                    label: label.clone(),
                    rev: Some(rev.clone()),
                    value,
                });
            }
        }
    }
    let items = results
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("internal read state error")?;
    Ok(Loaded {
        ranges,
        items,
        streaming,
    })
}

fn render_items(
    args: &Value,
    cancel: &AtomicBool,
    cap: usize,
    meta: Option<&mut Vec<Value>>,
    shares_override: Option<&[usize]>,
    mode: ReadMode<'_>,
    loaded: &Loaded,
) -> Result<String, String> {
    codec::check(cancel)?;
    let ranges = &loaded.ranges;
    let items = &loaded.items;
    let (files, numbers, budget) = parse_args(args, cap)?;
    let line_limit = if args.get("budget").is_some() || cap > codec::REPLY_BYTES {
        cap
    } else {
        4096
    };
    let mut demands = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        demands.push(match &item.value {
            Ok(s) => s.measured.unwrap_or_else(|| {
                demand(&s.text, ranges[i].as_ref().map_or(1, |r| r.start), numbers)
            }),
            Err(_) => 0,
        });
    }
    if let ReadMode::Measure(out) = mode {
        out.extend(demands);
        return Ok(String::new());
    }
    if matches!(mode, ReadMode::Private) {
        let errors: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                item.value
                    .as_ref()
                    .err()
                    .map(|e| format!("#{} {}", i + 1, short_error(e)))
            })
            .collect();
        if !errors.is_empty() {
            let message = errors.join("\n");
            return Err(if message.len() > cap {
                "reply metadata exceeds limit".into()
            } else {
                message
            });
        }
    }
    let shares = shares_override.map_or_else(|| allocate(&demands, budget), |s| s.to_vec());
    let failed = items.iter().any(|item| item.value.is_err());
    // Render each candidate with the same headers and stop as soon as it exceeds the cap.
    let try_render = |compact: bool, limits: Option<&[usize]>| -> Result<Option<String>, String> {
        let mut output = String::new();
        if compact {
            output.push_str(COMPACT_LEGEND);
        }
        if output.len() > cap {
            return Ok(None);
        }
        for (i, item) in items.iter().enumerate() {
            let part = format_item(
                item,
                ranges[i].as_ref(),
                i,
                ItemFormat {
                    share: shares[i],
                    numbers,
                    byte_limit: limits.map_or(usize::MAX, |l| l[i]),
                    compact,
                    line_limit,
                },
                None,
            )?;
            let extra = part.len() + usize::from(i != 0);
            if extra > cap.saturating_sub(output.len()) {
                return Ok(None);
            }
            if i != 0 {
                output.push('\n');
            }
            output.push_str(&part);
        }
        Ok(Some(output))
    };
    let long_input = files.iter().any(|v| {
        v.as_str()
            .or_else(|| v.get("path").and_then(Value::as_str))
            .is_some_and(|p| p.chars().nth(300).is_some())
    });
    let mut limits = vec![usize::MAX; items.len()];
    let ordinary = if long_input {
        None
    } else {
        try_render(false, None)?
    };
    let (output, compact_output) = if let Some(output) = ordinary {
        (output, false)
    } else if let Some(output) = try_render(true, None)? {
        (output, true)
    } else {
        // Measure each body once without allocating it. Both header formats use
        // these same reachable coordinates and scalar sizes.
        let mut bodies = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            bodies.push(match &item.value {
                Ok(s) if s.eof.is_none() && !s.text.is_empty() => {
                    let r = range_at(ranges, i)?;
                    Some(walk_render(
                        &s.text,
                        r,
                        shares[i],
                        numbers,
                        usize::MAX,
                        line_limit,
                        None,
                    ))
                }
                _ => None,
            });
        }
        let prepare = |compact: bool| -> Result<Vec<usize>, String> {
            let mut reserved = if compact { COMPACT_LEGEND.len() } else { 0 };
            reserved += items.len().saturating_sub(1);
            let mut wanted = Vec::with_capacity(items.len());
            let mut minimum = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                if let Some(body) = &bodies[i] {
                    let r = range_at(ranges, i)?;
                    let header = next_header(item, r, i, body.line, body.max_col, compact).len();
                    let full_header = complete_header(item, i, compact).len();
                    if body.complete && full_header + body.bytes <= header + body.first {
                        reserved = reserved.saturating_add(full_header);
                        wanted.push(body.bytes);
                        minimum.push(body.bytes);
                    } else {
                        reserved = reserved.saturating_add(header);
                        wanted.push(body.bytes);
                        minimum.push(body.first);
                    }
                } else {
                    let part = format_item(
                        item,
                        ranges[i].as_ref(),
                        i,
                        ItemFormat {
                            share: shares[i],
                            numbers,
                            byte_limit: usize::MAX,
                            compact,
                            line_limit,
                        },
                        None,
                    )?;
                    reserved = reserved.saturating_add(part.len());
                    wanted.push(0);
                    minimum.push(0);
                }
            }
            let base: usize = minimum.iter().sum();
            let available = cap
                .checked_sub(reserved)
                .ok_or("reply metadata exceeds limit")?;
            if base > available {
                return Err("reply metadata exceeds limit".into());
            }
            let residual: Vec<_> = wanted.iter().zip(&minimum).map(|(w, m)| w - m).collect();
            let extra = allocate(&residual, available - base);
            Ok(minimum.iter().zip(&extra).map(|(a, b)| a + b).collect())
        };
        let (compact, prepared) = if !long_input {
            match prepare(false) {
                Ok(limits) => (false, limits),
                Err(_) => (true, prepare(true)?),
            }
        } else {
            (true, prepare(true)?)
        };
        limits = prepared;
        (
            try_render(compact, Some(&limits))?.ok_or("reply metadata exceeds limit")?,
            compact,
        )
    };
    if let Some(meta) = meta {
        for (i, item) in items.iter().enumerate() {
            let path = files[i]
                .as_str()
                .or_else(|| files[i].get("path").and_then(Value::as_str))
                .unwrap_or("?");
            format_item(
                item,
                ranges[i].as_ref(),
                i,
                ItemFormat {
                    share: shares[i],
                    numbers,
                    byte_limit: limits[i],
                    compact: compact_output,
                    line_limit,
                },
                Some((path, meta)),
            )?;
        }
    }
    if failed { Err(output) } else { Ok(output) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, fs::File, sync::atomic::Ordering};

    fn setup() -> (tempfile::TempDir, Root) {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("project")).unwrap();
        fs::create_dir(temp.path().join("skills")).unwrap();
        let mut aliases = BTreeMap::new();
        aliases.insert("skills".into(), temp.path().join("skills"));
        let root = Root::new(&temp.path().join("project"), false, aliases).unwrap();
        (temp, root)
    }

    #[test]
    fn explicit_null_does_not_remove_read_constraints() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/a"), "private text").unwrap();
        let cancel = AtomicBool::new(false);
        for (field, error) in [
            ("rev", "invalid revision"),
            ("encoding", "unsupported encoding"),
            ("end", "invalid file entry"),
        ] {
            let mut file = json!({"path":"a"});
            file[field] = Value::Null;
            let mut meta = Vec::new();
            let err = read_private(
                &root,
                &json!({"files":["a",file]}),
                &cancel,
                codec::REPLY_BYTES,
                Some(&mut meta),
            )
            .unwrap_err();
            assert!(err.contains(error));
            assert!(!err.contains("private text"));
            assert!(meta.is_empty());
        }
        assert!(parse_range(&json!({"path":"a"})).is_ok());
    }

    #[test]
    fn locate_bounds_only_when_all_requested_starts_exist() {
        let cancel = AtomicBool::new(false);
        let text = "甲\r\n乙\r丙\n尾\n";
        let wanted = BTreeSet::from([1, 3]);
        let (positions, bound) = locate(text, &wanted, &cancel).unwrap();
        assert_eq!(bound, 3);
        assert_eq!(&text[positions[&3]..], "丙\n尾\n");
        let wanted = BTreeSet::from([1, 5]);
        let (positions, total) = locate(text, &wanted, &cancel).unwrap();
        assert_eq!(total, 4);
        assert!(!positions.contains_key(&5));
    }

    #[test]
    fn private_batch_shrinks_without_reopening_and_matches_fresh_reads() {
        let (temp, root) = setup();
        let path = temp.path().join("project/a");
        fs::write(&path, format!("甲\r\n{}\r尾", "😀\\\"".repeat(2000))).unwrap();
        let cancel = AtomicBool::new(false);
        let args = json!({"files":[{"path":"a","start":2},{"path":"a","start":1,"end":2}]});
        let caps = [10_000, 5_000, 2_500, 1_250];
        let expected: Vec<_> = caps
            .iter()
            .map(|&cap| {
                let mut meta = Vec::new();
                let text = read_private(&root, &args, &cancel, cap, Some(&mut meta)).unwrap();
                (text, meta)
            })
            .collect();
        let mut batch = PrivateBatch::load(&root, &args, &cancel, caps[0])
            .unwrap()
            .unwrap();
        fs::remove_file(&path).unwrap();
        for (&cap, (text, expected_meta)) in caps.iter().zip(expected) {
            let mut meta = Vec::new();
            assert_eq!(batch.render(cap, &cancel, &mut meta).unwrap(), text);
            assert_eq!(meta, expected_meta);
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(batch.render(1000, &cancel, &mut Vec::new()).is_err());
    }

    #[test]
    fn private_streaming_batch_matches_fresh_reads_at_each_cap() {
        use std::io::Write;
        let (temp, root) = setup();
        let mut file = File::create(temp.path().join("project/big")).unwrap();
        file.write_all("甲😀\r\n乙é\r丙\n".repeat(2000).as_bytes())
            .unwrap();
        file.set_len(codec::MAX_BYTES as u64 + 1).unwrap();
        drop(file);
        fs::write(temp.path().join("project/short"), "短\r\n尾").unwrap();
        let cancel = AtomicBool::new(false);
        let args = json!({"files":[{"path":"big","start":2,"column":2},
            {"path":"short"},{"path":"big","start":3}],"numbers":true});
        let mut batch = PrivateBatch::load(&root, &args, &cancel, 1000)
            .unwrap()
            .unwrap();
        assert!(batch.loaded.streaming);
        for cap in [1000, 500, 250, 125] {
            let mut actual_meta = Vec::new();
            let mut expected_meta = Vec::new();
            let actual = batch.render(cap, &cancel, &mut actual_meta);
            let expected = read_private(&root, &args, &cancel, cap, Some(&mut expected_meta));
            assert_eq!(actual, expected);
            assert_eq!(actual_meta, expected_meta);
        }
    }

    #[test]
    fn batch_size_follows_receipts_and_every_range_advances() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/a"), "甲\n乙\n").unwrap();
        let cancel = AtomicBool::new(false);
        let files: Vec<_> = (0..80)
            .map(|i| serde_json::json!({"path":"a","start":1+i%2,"end":1+i%2}))
            .collect();
        let mut meta = Vec::new();
        let out = read_with(
            &root,
            &json!({"files":files,"numbers":true}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(meta.len(), 80);
        assert!(meta.iter().all(|m| m["complete"] == true));
        assert_eq!(out.matches("1\t甲\n").count(), 40);
        assert_eq!(out.matches("2\t乙\n").count(), 40);
        meta.clear();
        read_with(
            &root,
            &json!({"files":files,"numbers":true,"budget":1}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(meta.len(), 80);
        assert!(meta.iter().all(|m| m["next"]["column"] == 2));
        let err = read(&root, &json!({"files":vec!["missing";2500]}), &cancel).unwrap_err();
        assert!(err.contains("split files"));
    }

    #[test]
    fn compact_receipts_fit_and_unicode_cursors_advance() {
        let (temp, root) = setup();
        let path = temp.path().join("skills").join("a".repeat(130));
        fs::write(&path, "甲").unwrap();
        let cancel = AtomicBool::new(false);
        let mut meta = Vec::new();
        let out = read_with(
            &root,
            &json!({"files":vec![path.to_string_lossy();160]}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap();
        assert!(out.starts_with(COMPACT_LEGEND));
        assert_eq!(out.matches('甲').count(), 160);
        assert!(
            meta.iter()
                .all(|m| m["complete"] == true && m["rev"].is_string())
        );
        fs::write(temp.path().join("project/a"), "甲".repeat(1000)).unwrap();
        let args = json!({"files":vec!["a";130],"numbers":true});
        let mut success = false;
        let mut refused = false;
        for cap in (5000..10000).step_by(200) {
            meta.clear();
            match read_with(&root, &args, &cancel, cap, Some(&mut meta)) {
                Ok(out) => {
                    success = true;
                    assert!(out.len() <= cap);
                    assert_eq!(meta.len(), 130);
                    assert!(meta.iter().all(|m| m["complete"] == true
                        || m["next"]["start"].as_u64().unwrap() > 1
                        || m["next"]["column"].as_u64().unwrap() > 1));
                }
                Err(e) => {
                    refused = true;
                    assert_eq!(e, "reply metadata exceeds limit");
                    assert!(meta.is_empty());
                }
            }
        }
        assert!(success && refused);
    }

    #[test]
    fn explicit_budget_extends_long_lines_and_unfit_receipts_split() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/a"), "x".repeat(9000)).unwrap();
        let cancel = AtomicBool::new(false);
        let default = read(&root, &json!({"files":["a"]}), &cancel).unwrap();
        assert_eq!(default.split_once('\n').unwrap().1.len(), 4096);
        let expanded = read(&root, &json!({"files":["a"],"budget":7000}), &cancel).unwrap();
        assert_eq!(expanded.split_once('\n').unwrap().1.len(), 7000);
        fs::write(temp.path().join("project/zh"), "甲".repeat(3000)).unwrap();
        let expanded = read(&root, &json!({"files":["zh"],"budget":2500}), &cancel).unwrap();
        assert_eq!(expanded.split_once('\n').unwrap().1, "甲".repeat(2500));
        let err = read_with(
            &root,
            &json!({"files":vec!["a";600]}),
            &cancel,
            codec::REPLY_BYTES,
            None,
        )
        .unwrap_err();
        assert_eq!(err, "reply metadata exceeds limit");
        let err = read(&root, &json!({"files":vec!["a";600]}), &cancel).unwrap_err();
        assert!(err.contains("split files"));
    }

    #[test]
    fn expanded_reads_and_structured_resume() {
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        let source = "a".repeat(100 * 1024);
        fs::write(temp.path().join("project/long"), &source).unwrap();
        let mut meta = Vec::new();
        let out = read_with(
            &root,
            &json!({"files":["long"]}),
            &cancel,
            256 * 1024,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(out.split_once('\n').unwrap().1, source);
        assert_eq!(meta[0]["complete"], true);
        let source = "字".repeat(20 * 1024);
        fs::write(temp.path().join("project/long"), &source).unwrap();
        meta.clear();
        let out = read_with(
            &root,
            &json!({"files":["long"]}),
            &cancel,
            256 * 1024,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(out.split_once('\n').unwrap().1, source);
        assert_eq!(meta[0]["complete"], true);
        meta.clear();
        let out = read_with(
            &root,
            &json!({"files":["long"]}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(out.split_once('\n').unwrap().1.len(), 4096 / 3 * 3);
        assert_eq!(meta[0]["next"]["column"], 1366);
        assert_eq!(meta[0]["next"]["rev"], meta[0]["rev"]);
    }

    #[test]
    fn expanded_batch_shares_budget_and_resumes() {
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        fs::write(temp.path().join("project/long"), "😀".repeat(50_000)).unwrap();
        fs::write(temp.path().join("project/short"), "ok").unwrap();
        let mut meta = Vec::new();
        let out = read_with(
            &root,
            &json!({"files":["long","short","long"]}),
            &cancel,
            256 * 1024,
            Some(&mut meta),
        )
        .unwrap();
        assert!(out.len() <= 256 * 1024);
        assert_eq!(meta[0]["complete"], false);
        assert_eq!(meta[1]["complete"], true);
        assert_eq!(meta[2]["complete"], false);
        let next = meta[0]["next"].clone();
        assert_eq!(next["rev"], meta[0]["rev"]);
        let column = next["column"].as_u64().unwrap() as usize;
        meta.clear();
        let out = read_with(
            &root,
            &json!({"files":[next]}),
            &cancel,
            256 * 1024,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(meta[0]["complete"], true);
        assert_eq!(
            out.split_once('\n').unwrap().1,
            "😀".repeat(50_000 - (column - 1))
        );
    }

    #[test]
    fn private_batch_errors_never_return_successful_text_or_metadata() {
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        fs::write(temp.path().join("project/a"), "private content").unwrap();
        let args = json!({"files":["a","missing","a"],"budget":200_000});
        let mut meta = Vec::new();
        let err = read_private(&root, &args, &cancel, 256 * 1024, Some(&mut meta)).unwrap_err();
        assert!(err.starts_with("#2 "));
        assert!(!err.contains("private content"));
        assert!(meta.is_empty());
        let err = read(&root, &args, &cancel).unwrap_err();
        assert!(err.contains("private content"));
    }

    #[test]
    fn measured_large_ranges_match_retained_ranges() {
        use std::io::Write;
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        let mut file = File::create(temp.path().join("project/big")).unwrap();
        file.write_all("甲\r\n乙\r丙\n尾\n".as_bytes()).unwrap();
        file.set_len(codec::MAX_BYTES as u64 + 1).unwrap();
        drop(file);
        let args = json!({"files":[{"path":"big","start":1,"end":2},
            {"path":"big","start":2,"column":2,"end":3}],"numbers":true});
        let mut measured = Vec::new();
        read_impl(
            &root,
            &args,
            &cancel,
            256 * 1024,
            None,
            None,
            ReadMode::Measure(&mut measured),
        )
        .unwrap();
        assert_eq!(measured, vec![8, 7]);
        let mut meta = Vec::new();
        let out = read_private(&root, &args, &cancel, 256 * 1024, Some(&mut meta)).unwrap();
        assert!(out.contains("1\t甲\n2\t乙\n"));
        assert!(out.contains("2\t\n3\t丙\n"));
        assert!(
            meta.iter()
                .all(|m| m["complete"] == true && m["readonly"] == true)
        );
    }

    #[test]
    fn metadata_resume_mixed_and_versions() {
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        let source = format!("甲\r\n{}\r乙\n尾", "😀".repeat(4000));
        fs::write(temp.path().join("project/mixed"), &source).unwrap();
        fs::write(
            temp.path().join("project/gbk"),
            [0xd6, 0xd0, 0x0d, 0x0a, 0xce, 0xc4],
        )
        .unwrap();
        let mut meta = Vec::new();
        let files = json!([{"path":"mixed"},{"path":"gbk","encoding":"gbk"}]);
        let out = read_with(
            &root,
            &json!({"files":files,"budget":512}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap();
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[1]["complete"], true);
        let mut collected = out
            .split_once('\n')
            .unwrap()
            .1
            .split("\n\"gbk\"")
            .next()
            .unwrap()
            .to_string();
        let mut next = meta[0]["next"].clone();
        loop {
            meta.clear();
            let out = read_with(
                &root,
                &json!({"files":[next],"budget":512}),
                &cancel,
                codec::REPLY_BYTES,
                Some(&mut meta),
            )
            .unwrap();
            collected.push_str(out.split_once('\n').unwrap().1);
            if meta[0]["complete"] == true {
                break;
            }
            next = meta[0]["next"].clone();
        }
        assert_eq!(collected, source.replace("\r\n", "\n").replace('\r', "\n"));
        let rev = meta[0]["rev"].clone();
        fs::write(temp.path().join("project/mixed"), "changed").unwrap();
        meta.clear();
        let err = read_with(
            &root,
            &json!({"files":[{"path":"mixed","rev":rev}]}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap_err();
        assert!(err.contains("revision mismatch"));
        assert!(!err.contains("changed"));
        assert_eq!(meta[0]["complete"], false);
        let err = read(
            &root,
            &json!({"files":[{"path":"mixed","rev":"a".repeat(200_000)}]}),
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("invalid revision"));
        assert!(!err.contains("changed"));
    }

    #[test]
    fn metadata_preserves_compact_paths_and_errors() {
        let (temp, root) = setup();
        let cancel = AtomicBool::new(false);
        let path = "a".repeat(200);
        fs::write(temp.path().join("project").join(&path), "😀".repeat(3000)).unwrap();
        let mut files = vec![json!({"path":path,"end":1,"encoding":"utf-8"}); 31];
        files.push(json!("missing"));
        let mut meta = Vec::new();
        let out = read_with(
            &root,
            &json!({"files":files}),
            &cancel,
            codec::REPLY_BYTES,
            Some(&mut meta),
        )
        .unwrap_err();
        assert!(out.starts_with("#N refers"));
        assert_eq!(meta.len(), 32);
        assert_eq!(meta[0]["next"]["path"], path);
        assert_eq!(meta[0]["next"]["end"], 1);
        assert_eq!(meta[0]["next"]["encoding"], "utf-8");
        assert!(meta[31]["error"].is_string());
        let out = read(&root, &json!({"files":[meta[0]["next"]]}), &cancel).unwrap();
        assert!(out.contains('😀'));
        meta.clear();
        let huge = "a".repeat(200_000);
        assert!(
            read_with(
                &root,
                &json!({"files":[huge]}),
                &cancel,
                codec::REPLY_BYTES,
                Some(&mut meta)
            )
            .is_err()
        );
        assert_eq!(meta[0]["complete"], false);
        assert!(meta[0]["error"].is_string());
    }

    #[test]
    fn ranges_encodings_and_alias() {
        let (temp, root) = setup();
        let raw = "甲\r\n乙\r丙\n末".as_bytes();
        fs::write(temp.path().join("project/- a"), raw).unwrap();
        fs::write(temp.path().join("skills/gbk"), [0xd6, 0xd0, 0xce, 0xc4]).unwrap();
        let cancel = AtomicBool::new(false);
        let result = read(
            &root,
            &json!({"files":[
            "- a", {"path":"- a","start":2,"end":3},
            {"path":"@skills/gbk","encoding":"gbk"}
        ],"numbers":true}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result.matches(&codec::revision(raw)).count(), 2);
        assert!(result.contains("1\t甲\n2\t乙\n3\t丙\n4\t末"));
        assert!(result.contains("2\t乙\n3\t丙\n"));
        assert!(result.contains("中文"));
        assert!(result.contains("@skills/gbk"));
    }

    #[test]
    fn budget_and_unicode_continuation() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/large"), "字".repeat(1_300)).unwrap();
        fs::write(temp.path().join("project/small"), "y".repeat(10)).unwrap();
        let cancel = AtomicBool::new(false);
        let full = read(
            &root,
            &json!({"files":["large","small","small"],"budget":12000,
            "numbers":true}),
            &cancel,
        )
        .unwrap();
        assert_eq!(full.matches(" complete").count(), 3);
        let clipped = read(&root, &json!({"files":["large"],"budget":512}), &cancel).unwrap();
        assert!(clipped.contains("\"column\":513"));
        let next = read(
            &root,
            &json!({"files":[{"path":"large","column":513}],"budget":512}),
            &cancel,
        )
        .unwrap();
        assert!(next.contains("\"column\":1025"));
        assert_eq!(next.matches('字').count(), 512);
    }

    #[test]
    fn errors_eof_and_cancellation() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/a"), b"abc\n").unwrap();
        fs::write(temp.path().join("project/empty"), b"").unwrap();
        fs::write(temp.path().join("project/binary"), b"a\0b").unwrap();
        let cancel = AtomicBool::new(false);
        let err = read(
            &root,
            &json!({"files":["a","missing","binary",
            {"path":"a","column":9},{"path":"a","start":2},"empty"]}),
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("abc\n"));
        assert!(err.contains("ERROR"));
        assert!(err.contains("column past end"));
        assert!(err.contains("EOF (lines=1)"));
        assert!(err.contains("EOF (lines=0)"));
        cancel.store(true, Ordering::Relaxed);
        assert!(read(&root, &json!({"files":["a"]}), &cancel).is_err());
        assert!(
            read(
                &root,
                &json!({"files":["a"],"extra":1}),
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn million_lines_and_size_limit() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/log"), b"x\n".repeat(1_000_000)).unwrap();
        let big = File::create(temp.path().join("project/big")).unwrap();
        big.set_len(codec::MAX_BYTES as u64 + 1).unwrap();
        let cancel = AtomicBool::new(false);
        let result = read(
            &root,
            &json!({"files":[
            {"path":"log","start":999991,"end":1000000},
            {"path":"log","start":1,"end":10},
            {"path":"log","start":1000001}
        ],"numbers":true}),
            &cancel,
        )
        .unwrap();
        assert!(result.contains("999991\tx\n"));
        assert!(result.contains("1000000\tx\n"));
        assert!(result.contains("1\tx\n"));
        assert!(result.contains("EOF (lines=1000000)"));
        let err = read(&root, &json!({"files":["big"]}), &cancel).unwrap_err();
        assert!(err.contains("binary file"));
    }

    #[test]
    fn mixed_newlines_resume_and_encodings() {
        let (temp, root) = setup();
        let source = format!("甲\r\n{}\r乙\n尾", "😀".repeat(700));
        fs::write(temp.path().join("project/mixed"), &source).unwrap();
        let mut utf16 = vec![0xff, 0xfe];
        for unit in "中文\r\n末".encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        fs::write(temp.path().join("project/utf16"), utf16).unwrap();
        fs::write(temp.path().join("project/gbk"), [0xd6, 0xd0, 0xce, 0xc4]).unwrap();
        let cancel = AtomicBool::new(false);
        let batch = read(
            &root,
            &json!({"files":["mixed","utf16",
            {"path":"gbk","encoding":"gbk"},{"path":"gbk","encoding":"utf-8"}]}),
            &cancel,
        )
        .unwrap_err();
        assert!(batch.contains("中文\n末"));
        assert!(batch.contains("中文"));
        assert!(batch.contains("ERROR"));
        let mut request = json!({"path":"mixed"});
        let mut collected = String::new();
        loop {
            let result = read(&root, &json!({"files":[request],"budget":512}), &cancel).unwrap();
            let (head, body) = result.split_once('\n').unwrap();
            collected.push_str(body);
            if let Some((_, next)) = head.split_once("next=") {
                request = serde_json::from_str(next).unwrap();
            } else {
                assert!(head.ends_with(" complete"));
                break;
            }
        }
        assert_eq!(collected, source.replace("\r\n", "\n").replace('\r', "\n"));
    }

    #[test]
    fn million_character_line_and_path_limits() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/long"), "字".repeat(1_000_000)).unwrap();
        let cancel = AtomicBool::new(false);
        let result = read(
            &root,
            &json!({"files":[{"path":"long","column":999990}],
            "budget":512}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result.matches('字').count(), 11);
        assert!(result.contains(" complete"));
        let result = read(
            &root,
            &json!({"files":[{"path":"long","column":500000}],
            "budget":512}),
            &cancel,
        )
        .unwrap();
        assert!(result.contains(r#""column":500512"#));
        let deep = "a/".repeat(257) + "file";
        let huge = "a".repeat(200_000);
        let invalid = "a/".repeat(257) + "NUL";
        let err = read(&root, &json!({"files":[deep,huge]}), &cancel).unwrap_err();
        assert!(err.contains("path does not exist"));
        assert!(err.contains("path exceeds 32767 UTF-16 units"));
        assert!(err.len() < 1000);
        let err = read(&root, &json!({"files":[invalid]}), &cancel).unwrap_err();
        assert!(err.contains("device name forbidden"));
    }

    #[test]
    fn encoded_numbered_continuation_keeps_range() {
        let (temp, root) = setup();
        let mut raw = b"first\r\n".to_vec();
        raw.extend([0xd6, 0xd0].repeat(700));
        raw.extend(b"\r\nlast");
        fs::write(temp.path().join("project/gbk"), raw).unwrap();
        let cancel = AtomicBool::new(false);
        let first = read(
            &root,
            &json!({"files":[{"path":"gbk","start":2,"end":2,"encoding":"gbk"}],
                "numbers":true,"budget":512}),
            &cancel,
        )
        .unwrap();
        let (head, body) = first.split_once('\n').unwrap();
        assert_eq!(body, format!("2\t{}", "中".repeat(510)));
        let next: Value = serde_json::from_str(head.split_once("next=").unwrap().1).unwrap();
        assert_eq!(next["column"], 511);
        assert_eq!(next["end"], 2);
        assert_eq!(next["encoding"], "gbk");
        let second = read(
            &root,
            &json!({"files":[next],"numbers":true,"budget":512}),
            &cancel,
        )
        .unwrap();
        assert!(second.contains(&format!("2\t{}\n", "中".repeat(190))));
        assert!(second.contains(" complete"));
        assert!(!second.contains("last"));
    }

    #[test]
    fn large_utf8_ranges_are_readonly_and_stop_early() {
        use std::io::Write;
        let (temp, root) = setup();
        let path = temp.path().join("project/big");
        let mut file = File::create(path).unwrap();
        // Split a UTF-8 scalar and a CRLF across buffer boundaries.
        file.write_all("甲\r\n乙\r丙\n".as_bytes()).unwrap();
        file.write_all("字".repeat(30_000).as_bytes()).unwrap();
        file.write_all("😀\r\n尾\n".as_bytes()).unwrap();
        file.set_len(codec::MAX_BYTES as u64 + 1).unwrap();
        drop(file);
        let cancel = AtomicBool::new(false);
        let out = read(
            &root,
            &json!({"files":[
            {"path":"big","start":1,"end":3},
            {"path":"big","start":4,"column":30001,"end":5}
        ],"numbers":true}),
            &cancel,
        )
        .unwrap();
        assert_eq!(out.matches("readonly complete").count(), 2);
        assert!(!out.contains("rev="));
        assert!(out.contains("1\t甲\n2\t乙\n3\t丙\n"));
        assert!(out.contains("4\t😀\n5\t尾\n"));
        let err = read(
            &root,
            &json!({"files":[{"path":"big","encoding":"gbk"}]}),
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("UTF-8 only"));
    }

    #[test]
    fn tiny_budget_batch_continuations_advance() {
        let (temp, root) = setup();
        fs::write(temp.path().join("project/a"), "甲\r\n乙").unwrap();
        let cancel = AtomicBool::new(false);
        let out = read(
            &root,
            &json!({"files":["a","a","a"],"numbers":true,"budget":1}),
            &cancel,
        )
        .unwrap();
        assert_eq!(out.matches("1\t甲").count(), 3);
        assert_eq!(out.matches(r#""column":2"#).count(), 3);
        let next = serde_json::from_str::<Value>(
            out.lines().next().unwrap().split_once("next=").unwrap().1,
        )
        .unwrap();
        let out = read(
            &root,
            &json!({"files":[next],"numbers":true,"budget":1}),
            &cancel,
        )
        .unwrap();
        assert!(out.contains("1\t\n"));
        assert!(out.contains(r#""start":2"#));
        assert!(read(&root, &json!({"files":["a"],"budget":0}), &cancel).is_err());
    }

    #[test]
    fn large_utf8_and_crlf_split_at_buffer_boundary() {
        use std::io::Write;
        let (temp, root) = setup();
        for (name, suffix) in [("utf8", "😀\r\n尾\n"), ("crlf", "\r\n尾\n")] {
            let mut file = File::create(temp.path().join("project").join(name)).unwrap();
            file.write_all(&vec![b'x'; 65_538]).unwrap();
            file.write_all(suffix.as_bytes()).unwrap();
            file.set_len(codec::MAX_BYTES as u64 + 1).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let out = read(
            &root,
            &json!({"files":[
            {"path":"utf8","column":65539,"end":2},
            {"path":"crlf","column":65539,"end":2}
        ],"numbers":true}),
            &cancel,
        )
        .unwrap();
        assert!(out.contains("1\t😀\n2\t尾\n"));
        assert!(out.contains("1\t\n2\t尾\n"));
    }

    #[test]
    fn reply_limit_preserves_unicode_and_numbered_pages() {
        let (temp, root) = setup();
        let source = format!("{}\r\n{}\r尾", "甲😀乙".repeat(6000), "😀字".repeat(5000));
        fs::write(temp.path().join("project/a"), &source).unwrap();
        let cancel = AtomicBool::new(false);
        for numbers in [false, true] {
            let mut request = json!({"path":"a"});
            let mut collected = String::new();
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages < 100);
                let out = read(
                    &root,
                    &json!({"files":[request],"numbers":numbers,"budget":u64::MAX}),
                    &cancel,
                )
                .unwrap();
                assert!(out.len() <= codec::REPLY_BYTES);
                let (head, body) = out.split_once('\n').unwrap();
                if numbers {
                    for line in body.split_inclusive('\n') {
                        collected.push_str(line.split_once('\t').unwrap().1);
                    }
                } else {
                    collected.push_str(body);
                }
                if let Some((_, next)) = head.split_once("next=") {
                    let next: Value = serde_json::from_str(next).unwrap();
                    assert_ne!(next, request);
                    request = next;
                } else {
                    break;
                }
            }
            assert!(pages > 3);
            assert_eq!(collected, source.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }

    #[test]
    fn all_long_path_errors_fit_and_keep_each_error() {
        let (_, root) = setup();
        let cancel = AtomicBool::new(false);
        let files: Vec<_> = (0..32)
            .map(|n| format!("{}{}", "😀".repeat(33000), n))
            .collect();
        let out = read(&root, &json!({"files":files}), &cancel).unwrap_err();
        assert!(out.len() <= codec::REPLY_BYTES);
        assert_eq!(out.matches(" ERROR ").count(), 32);
        assert!(out.contains("#1 ERROR"));
        assert!(out.contains("#32 ERROR"));
        assert_eq!(out.matches("path exceeds 32767 UTF-16 units").count(), 32);
    }

    #[test]
    fn compact_next_reuses_original_entry() {
        let (temp, root) = setup();
        let name = "a".repeat(200);
        fs::write(temp.path().join("project").join(&name), "😀".repeat(2000)).unwrap();
        let cancel = AtomicBool::new(false);
        let files = vec![json!({"path":name,"end":1,"encoding":"utf-8"}); 32];
        let out = read(&root, &json!({"files":files,"numbers":true}), &cancel).unwrap();
        assert!(out.len() <= codec::REPLY_BYTES);
        assert!(out.starts_with("#N refers to files entry N."));
        let head = out.lines().find(|line| line.starts_with("#1 ")).unwrap();
        let next: Value = serde_json::from_str(head.split_once("next=").unwrap().1).unwrap();
        assert!(next.get("path").is_none());
        assert!(next["column"].as_u64().unwrap() > 1);
        let mut original = files[0].clone();
        original["start"] = next["start"].clone();
        original["column"] = next["column"].clone();
        let resumed = read(&root, &json!({"files":[original]}), &cancel).unwrap();
        assert!(resumed.contains("😀"));
    }

    #[test]
    fn long_line_byte_limit_keeps_scalar_and_continuation_intact() {
        let (temp, root) = setup();
        let source = format!("{}😀{}\n尾", "A".repeat(4095), "Ab09+/".repeat(2500));
        fs::write(temp.path().join("project/line"), &source).unwrap();
        let cancel = AtomicBool::new(false);
        for numbers in [false, true] {
            let mut request = json!({"path":"line"});
            let mut result = String::new();
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages < 10);
                let out = read(
                    &root,
                    &json!({"files":[request],"numbers":numbers}),
                    &cancel,
                )
                .unwrap();
                let (heading, body) = out.split_once('\n').unwrap();
                let mut first_line_bytes = 0;
                for line in body.split_inclusive('\n') {
                    let text = if numbers {
                        line.split_once('\t').unwrap().1
                    } else {
                        line
                    };
                    assert!(text.trim_end_matches('\n').len() <= 4096);
                    first_line_bytes += text.len();
                    result.push_str(text);
                }
                if pages == 1 {
                    assert_eq!(first_line_bytes, 4095);
                }
                if let Some((_, next)) = heading.split_once("next=") {
                    let next: Value = serde_json::from_str(next).unwrap();
                    if pages == 1 {
                        assert_eq!(next["column"], 4096);
                    }
                    assert_ne!(next, request);
                    request = next;
                } else {
                    break;
                }
            }
            assert!(pages > 4);
            assert_eq!(result, source);
        }
        let out = read(&root, &json!({"files":["line"],"budget":5}), &cancel).unwrap();
        let (heading, body) = out.split_once('\n').unwrap();
        assert_eq!(body, "AAAAA");
        assert!(heading.contains(r#""column":6"#));
    }
}

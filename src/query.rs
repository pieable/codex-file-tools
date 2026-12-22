//! Declarative JSON and JSONL queries. Each input is scanned independently.
use crate::{
    codec,
    extract::Plan,
    fsroot::{Kind, Root},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::atomic::AtomicBool,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    files: Vec<String>,
    query: Query,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    format: Option<String>,
    from: Option<String>,
    #[serde(default)]
    entries: bool,
    #[serde(rename = "where")]
    filters: Option<Value>,
    select: Option<Vec<String>>,
    group: Option<String>,
    limit: Option<usize>,
    offset: Option<u64>,
}

fn pointer(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Ok(String::new());
    }
    if !path.starts_with('/') {
        return Ok(format!("/{}", path.replace('~', "~0").replace('/', "~1")));
    }
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        if b == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return Err("invalid JSON Pointer escape".into());
        }
    }
    Ok(path.to_owned())
}

// Normalize decimal notation without converting through floating point.
fn number_key(v: &Value) -> Result<String, String> {
    let text = v.as_number().ok_or("expected number")?.as_str();
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(i) => (
            &text[..i],
            text[i + 1..]
                .parse::<i64>()
                .map_err(|_| "number exponent out of range")?,
        ),
        None => (text, 0),
    };
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let decimals = mantissa.split_once('.').map_or(0, |(_, tail)| tail.len()) as i64;
    let digits = mantissa.replace('.', "");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Ok("0".into());
    }
    let trimmed = digits.trim_end_matches('0');
    let exponent = exponent
        .checked_sub(decimals)
        .and_then(|e| e.checked_add((digits.len() - trimmed.len()) as i64))
        .ok_or("number exponent out of range")?;
    Ok(format!(
        "{}{trimmed}e{exponent}",
        if negative { "-" } else { "" }
    ))
}

fn equal(a: &Value, b: &Value) -> Result<bool, String> {
    if a.is_number() && b.is_number() {
        if let (Some(a), Some(b)) = (a.as_u64(), b.as_u64()) {
            return Ok(a == b);
        }
        if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
            return Ok(a == b);
        }
        Ok(number_key(a)? == number_key(b)?)
    } else {
        Ok(a == b)
    }
}

#[derive(Clone, Copy)]
enum Record<'a> {
    Full(&'a Value),
    Fields(&'a Plan, &'a [Option<Value>]),
}
impl<'a> Record<'a> {
    fn pointer(self, path: &str) -> Option<&'a Value> {
        match self {
            Self::Full(row) => row.pointer(path),
            Self::Fields(plan, values) => values[plan.slot(path)].as_ref(),
        }
    }
    fn whole(self) -> &'a Value {
        match self {
            Self::Full(row) => row,
            Self::Fields(..) => unreachable!("whole record requires full decoding"),
        }
    }
}

struct Filter(Vec<(String, Value)>);
impl Filter {
    fn matches(&self, row: Record<'_>) -> Result<bool, String> {
        self.matches_from(row, 0)
    }
    fn matches_from(&self, row: Record<'_>, start: usize) -> Result<bool, String> {
        for (path, value) in &self.0[start..] {
            let Some(actual) = row.pointer(path) else {
                return Ok(false);
            };
            if !equal(actual, value)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum IndexKey<'a> {
    Null,
    Bool(bool),
    String(&'a str),
    Number(String),
}

fn index_key(value: &Value) -> Result<IndexKey<'_>, String> {
    match value {
        Value::Null => Ok(IndexKey::Null),
        Value::Bool(b) => Ok(IndexKey::Bool(*b)),
        Value::String(s) => Ok(IndexKey::String(s)),
        Value::Number(_) => Ok(IndexKey::Number(number_key(value)?)),
        _ => Err("expected scalar".into()),
    }
}

fn scalar_key(value: &Value) -> Result<String, String> {
    if value.is_number() {
        Ok(format!("n:{}", number_key(value)?))
    } else {
        Ok(format!("j:{value}"))
    }
}

// Index the first differing field after checking the common prefix in order.
struct FilterIndex<'a> {
    prefix: &'a [(String, Value)],
    path: &'a str,
    cases: BTreeMap<IndexKey<'a>, Vec<usize>>,
    remaining: usize,
}

impl<'a> FilterIndex<'a> {
    fn new(filters: &'a [Filter]) -> Option<Self> {
        if filters.len() < 2 {
            return None;
        }
        let first = &filters.first()?.0;
        if filters.iter().any(|filter| filter.0.len() != first.len()) {
            return None;
        }
        let mut slot = 0;
        while slot < first.len() {
            let (path, value) = &first[slot];
            if filters.iter().any(|filter| filter.0[slot].0 != *path) {
                return None;
            }
            let mut different = false;
            for filter in filters {
                let other = &filter.0[slot].1;
                if value != other && !equal(value, other).ok()? {
                    different = true;
                    break;
                }
            }
            if different {
                break;
            }
            slot += 1;
        }
        if slot == first.len() {
            return None;
        }
        let path = first[slot].0.as_str();
        let mut cases: BTreeMap<IndexKey<'a>, Vec<usize>> = BTreeMap::new();
        for (i, filter) in filters.iter().enumerate() {
            let value = &filter.0[slot].1;
            cases.entry(index_key(value).ok()?).or_default().push(i);
        }
        Some(Self {
            prefix: &first[..slot],
            path,
            cases,
            remaining: slot + 1,
        })
    }

    // Return false when the ordinary ordered comparison must handle the row.
    fn dispatch(
        &self,
        row: Record<'_>,
        filters: &[Filter],
        mut consume: impl FnMut(usize) -> Result<(), String>,
    ) -> Result<bool, String> {
        for (path, value) in self.prefix {
            let Some(actual) = row.pointer(path) else {
                return Ok(true);
            };
            if !equal(actual, value)? {
                return Ok(true);
            }
        }
        let Some(value) = row.pointer(self.path) else {
            return Ok(true);
        };
        if value.is_array() || value.is_object() {
            return Ok(true);
        }
        let Ok(key) = index_key(value) else {
            return Ok(false);
        };
        if let Some(cases) = self.cases.get(&key) {
            for &i in cases {
                if filters[i].matches_from(row, self.remaining)? {
                    consume(i)?;
                }
            }
        }
        Ok(true)
    }
}

struct Case {
    matched: u64,
    rows: Vec<Value>,
    row_bytes: Vec<usize>,
    next: Option<u64>,
    groups: BTreeMap<Option<String>, (Value, u64)>,
}

struct SizeBudget(usize);
impl Write for SizeBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.0 {
            return Err(std::io::Error::other("response limit"));
        }
        self.0 -= bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Case {
    fn new() -> Self {
        Self {
            matched: 0,
            rows: Vec::new(),
            row_bytes: Vec::new(),
            next: None,
            groups: BTreeMap::new(),
        }
    }
    fn finish(self, selected: bool, grouped: bool) -> Value {
        let mut result = json!({"matched":self.matched});
        if selected {
            result["rows"] = self.rows.into();
        }
        if grouped {
            result["groups"] = self
                .groups
                .into_iter()
                .map(|(key, (value, count))| {
                    if key.is_none() {
                        json!({"missing":true,"count":count})
                    } else {
                        Value::Object(serde_json::Map::from_iter([
                            ("value".into(), value),
                            ("count".into(), count.into()),
                        ]))
                    }
                })
                .collect::<Vec<_>>()
                .into();
        }
        if let Some(next) = self.next {
            result["next"] = next.into();
        }
        result
    }
}

fn digits(n: u64) -> usize {
    if n == 0 { 1 } else { n.ilog10() as usize + 1 }
}

fn encoded_size<T: serde::Serialize + ?Sized>(value: &T) -> Option<usize> {
    let mut budget = SizeBudget(codec::REPLY_BYTES);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(codec::REPLY_BYTES - budget.0)
}

const TOO_LARGE: &str =
    "query exceeds response limit; select fewer fields or query fewer files and conditions";
const ROW_TOO_LARGE: &str = "query row exceeds response limit; select fewer fields";
const GROUP_TOO_LARGE: &str = "query groups exceed response limit; narrow the filter or omit group";
const NEXT_FIELD: usize = b",\"next\":".len();

// All retained output shares one budget. Extra rows can be displaced by
// mandatory counts, groups, and the first row of each case.
struct Results {
    cases: Vec<Case>,
    used: usize,
    offset: u64,
}

impl Results {
    fn set_next(&mut self, index: usize, next: u64) -> Result<(), String> {
        let old = self.cases[index].next;
        if old.is_some_and(|n| n <= next) {
            return Ok(());
        }
        let added = NEXT_FIELD + digits(next);
        let previous = old.map_or(0, |n| NEXT_FIELD + digits(n));
        self.used = self.used + added - previous;
        self.cases[index].next = Some(next);
        self.make_room(0)
    }

    fn make_room(&mut self, amount: usize) -> Result<(), String> {
        while self.used.saturating_add(amount) > codec::REPLY_BYTES {
            // A cursor can cost more than a short row. Only choose a case
            // when removing all its extra rows would save bytes overall.
            let mut candidate = None;
            for (index, case) in self.cases.iter().enumerate().rev() {
                if case.rows.len() <= 1 {
                    continue;
                }
                let next = self.offset.checked_add(1).ok_or("offset overflow")?;
                let old_cost = case.next.map_or(0, |n| NEXT_FIELD + digits(n));
                let new_cost = NEXT_FIELD + digits(next);
                let removed = case.row_bytes.iter().skip(1).sum::<usize>() + case.rows.len() - 1;
                if removed + old_cost > new_cost {
                    candidate = Some(index);
                    break;
                }
            }
            let index = candidate.ok_or(TOO_LARGE)?;
            let case = &mut self.cases[index];
            while case.rows.len() > 1 && self.used.saturating_add(amount) > codec::REPLY_BYTES {
                let bytes = case.row_bytes.pop().expect("extra row");
                case.rows.pop();
                self.used -= bytes + 1;
                let next = self
                    .offset
                    .checked_add(case.rows.len() as u64)
                    .ok_or("offset overflow")?;
                let previous = case.next.map_or(0, |n| NEXT_FIELD + digits(n));
                if case.next.is_none_or(|n| next < n) {
                    let added = NEXT_FIELD + digits(next);
                    self.used = self.used + added - previous;
                    case.next = Some(next);
                }
            }
        }
        Ok(())
    }

    fn consume(
        &mut self,
        index: usize,
        row: Record<'_>,
        select: Option<&[(String, String)]>,
        group: Option<&str>,
        limit: usize,
    ) -> Result<(), String> {
        let matched = self.cases[index].matched;
        let count = matched.checked_add(1).ok_or("match count overflow")?;
        let growth = digits(count) - digits(matched);
        self.make_room(growth)?;
        self.used += growth;
        self.cases[index].matched = count;

        if let Some(path) = group {
            let value = row.pointer(path);
            if value.is_some_and(|v| v.is_array() || v.is_object()) {
                return Err("group field must be scalar or missing".into());
            }
            if value.is_some_and(|v| encoded_size(v).is_none()) {
                return Err("query group exceeds response limit; omit group".into());
            }
            let key = match value {
                None => None,
                Some(v) => Some(scalar_key(v)?),
            };
            if let Some((_, n)) = self.cases[index].groups.get(&key) {
                let new = n.checked_add(1).ok_or("group count overflow")?;
                let growth = digits(new) - digits(*n);
                self.make_room(growth).map_err(|e| {
                    if e == TOO_LARGE {
                        GROUP_TOO_LARGE.into()
                    } else {
                        e
                    }
                })?;
                self.used += growth;
                self.cases[index].groups.get_mut(&key).unwrap().1 = new;
            } else {
                let entry = match value {
                    None => json!({"missing":true,"count":1}),
                    Some(v) => json!({"value":v,"count":1}),
                };
                let bytes = encoded_size(&entry)
                    .ok_or("query group exceeds response limit; omit group")?
                    + usize::from(!self.cases[index].groups.is_empty());
                self.make_room(bytes).map_err(|e| {
                    if e == TOO_LARGE {
                        GROUP_TOO_LARGE.into()
                    } else {
                        e
                    }
                })?;
                self.used += bytes;
                self.cases[index]
                    .groups
                    .insert(key, (value.cloned().unwrap_or(Value::Null), 1));
            }
        }

        if let Some(fields) = select
            && matched >= self.offset
        {
            let case = &self.cases[index];
            if case.rows.len() >= limit || case.next.is_some() {
                self.set_next(index, matched)?;
            } else {
                let whole = fields.len() == 1 && fields[0].0.is_empty();
                let mut budget = SizeBudget(codec::REPLY_BYTES);
                let valid = if whole {
                    serde_json::to_writer(&mut budget, row.whole()).is_ok()
                } else {
                    budget.0 -= 2; // braces
                    let mut first = true;
                    fields.iter().all(|(name, path)| {
                        let Some(value) = row.pointer(path) else {
                            return true;
                        };
                        let punctuation = if first { 1 } else { 2 };
                        first = false;
                        budget.0 = match budget.0.checked_sub(punctuation) {
                            Some(n) => n,
                            None => return false,
                        };
                        serde_json::to_writer(&mut budget, name).is_ok()
                            && serde_json::to_writer(&mut budget, value).is_ok()
                    })
                };
                let bytes = codec::REPLY_BYTES - budget.0;
                let extra = !self.cases[index].rows.is_empty();
                if !valid || bytes.saturating_add(usize::from(extra)) > codec::REPLY_BYTES {
                    if !extra {
                        return Err(ROW_TOO_LARGE.into());
                    }
                    self.set_next(index, matched)?;
                } else {
                    if !extra {
                        self.make_room(bytes)?;
                    }
                    let value = if whole {
                        row.whole().clone()
                    } else {
                        let mut obj = serde_json::Map::new();
                        for (name, path) in fields {
                            if let Some(v) = row.pointer(path) {
                                obj.insert(name.clone(), v.clone());
                            }
                        }
                        Value::Object(obj)
                    };
                    self.used += bytes + usize::from(extra);
                    self.cases[index].rows.push(value);
                    self.cases[index].row_bytes.push(bytes);
                    if extra {
                        // Account for the row before choosing which case to trim.
                        // Its cursor can cost more than the row itself.
                        self.make_room(0)?;
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn read(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Value, String> {
    if args
        .get("query")
        .and_then(Value::as_object)
        .is_some_and(|q| q.values().any(Value::is_null))
    {
        return Err("query fields cannot be null".into());
    }
    let req: Request =
        serde_json::from_value(args.clone()).map_err(|_| "invalid query arguments")?;
    let q = req.query;
    if req.files.is_empty() {
        return Err("query requires file paths".into());
    }
    if q.format
        .as_deref()
        .is_some_and(|f| !matches!(f, "json" | "jsonl"))
    {
        return Err("format must be json or jsonl".into());
    }
    if q.select.as_ref().is_some_and(Vec::is_empty)
        || q.limit == Some(0)
        || (q.select.is_none() && (q.limit.is_some() || q.offset.is_some()))
    {
        return Err(
            "select requires fields; limit and offset require select, with positive limit".into(),
        );
    }
    let from = q.from.as_deref().map(pointer).transpose()?;
    let group = q.group.as_deref().map(pointer).transpose()?;
    let mut select = q
        .select
        .as_ref()
        .map(|fields| {
            fields
                .iter()
                .map(|s| Ok((s.clone(), pointer(s)?)))
                .collect::<Result<Vec<_>, String>>()
        })
        .transpose()?;
    if let Some(fields) = &mut select {
        let mut seen = std::collections::BTreeSet::new();
        fields.retain(|(name, _)| seen.insert(name.clone()));
    }
    let multiple = q.filters.as_ref().is_some_and(Value::is_array);
    let filters: Vec<&Value> = match &q.filters {
        Some(Value::Array(a)) if !a.is_empty() => a.iter().collect(),
        Some(Value::Array(_)) => return Err("where requires conditions".into()),
        Some(v) => vec![v],
        None => vec![],
    };
    let filters = if filters.is_empty() {
        vec![Filter(vec![])]
    } else {
        filters
            .into_iter()
            .map(|v| {
                let obj = v.as_object().ok_or("where must contain objects")?;
                obj.iter()
                    .map(|(key, value)| {
                        if value.is_array() || value.is_object() {
                            return Err("where values must be scalars".into());
                        }
                        Ok((pointer(key)?, value.clone()))
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .map(Filter)
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    let count = req.files.len().saturating_mul(filters.len());
    let case_base =
        encoded_size(&Case::new().finish(select.is_some(), group.is_some())).ok_or(TOO_LARGE)?;
    let mut used = count.saturating_mul(case_base);
    if multiple {
        used = used
            .saturating_add(b"{\"cases\":[]}".len().saturating_mul(req.files.len()))
            .saturating_add(
                req.files
                    .len()
                    .saturating_mul(filters.len().saturating_sub(1)),
            );
    }
    if req.files.len() > 1 {
        used = used.saturating_add(b"{\"items\":[]}".len() + req.files.len() - 1);
        for path in &req.files {
            used = used
                .saturating_add(b",\"path\":".len())
                .saturating_add(encoded_size(path).ok_or(TOO_LARGE)?);
        }
    }
    if used > codec::REPLY_BYTES {
        return Err(TOO_LARGE.into());
    }
    let paths: Vec<&str> = filters
        .iter()
        .flat_map(|f| f.0.iter().map(|(p, _)| p.as_str()))
        .chain(select.iter().flatten().map(|(_, p)| p.as_str()))
        .chain(group.iter().map(String::as_str))
        .collect();
    let full_record = paths.contains(&"");
    let plan = Plan::new(paths);
    let full_record = full_record || plan.overlaps();
    let mut results = Results {
        cases: (0..count).map(|_| Case::new()).collect(),
        used,
        offset: q.offset.unwrap_or(0),
    };
    let index = FilterIndex::new(&filters);
    for (file_index, path) in req.files.iter().enumerate() {
        codec::check(cancel)?;
        let resolved = root.resolve(path, Kind::File)?;
        let file = root.open_read(&resolved, &resolved)?;
        let format = q.format.as_deref().unwrap_or_else(|| {
            match Path::new(path).extension().and_then(|e| e.to_str()) {
                Some(e) if e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("ndjson") => {
                    "jsonl"
                }
                _ => "json",
            }
        });
        if format == "jsonl" && from.is_some() {
            return Err("from requires JSON format".into());
        }
        if format == "jsonl" && q.entries {
            return Err("entries requires JSON format".into());
        }
        let mut consume = |row: Record<'_>| -> Result<(), String> {
            codec::check(cancel)?;
            let mut consume_case = |case_index| {
                results.consume(
                    file_index * filters.len() + case_index,
                    row,
                    select.as_deref(),
                    group.as_deref(),
                    q.limit.unwrap_or(20),
                )
            };
            if let Some(index) = &index
                && index.dispatch(row, &filters, &mut consume_case)?
            {
                return Ok(());
            }
            for (case_index, filter) in filters.iter().enumerate() {
                if filter.matches(row)? {
                    consume_case(case_index)?;
                }
            }
            Ok(())
        };
        if format == "json" {
            let mut bytes = Vec::new();
            let mut input = file.take(codec::MAX_BYTES as u64 + 1);
            let mut buf = [0u8; 8192];
            loop {
                codec::check(cancel)?;
                let n = input
                    .read(&mut buf)
                    .map_err(|e| format!("cannot read {path}: {e}"))?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            if bytes.len() > codec::MAX_BYTES {
                return Err(format!("{path}: JSON exceeds 16 MiB; use JSONL"));
            }
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
            if crate::extract::has_reserved_key(bytes) {
                return Err(format!(
                    "{path}: reserved JSON object key $serde_json::private::Number"
                ));
            }
            let mut doc: Value =
                serde_json::from_slice(bytes).map_err(|e| format!("{path}: invalid JSON: {e}"))?;
            let selected = doc
                .pointer_mut(from.as_deref().unwrap_or(""))
                .ok_or("from field not found")?;
            if q.entries {
                let Value::Object(object) = selected.take() else {
                    return Err("entries requires a JSON object".into());
                };
                // serde_json's default map orders keys lexicographically by UTF-8 bytes.
                let mut row = json!({"key":null,"value":null});
                for (key, value) in object {
                    let fields = row.as_object_mut().expect("entry record is an object");
                    *fields.get_mut("key").expect("entry key") = Value::String(key);
                    *fields.get_mut("value").expect("entry value") = value;
                    consume(Record::Full(&row))?;
                }
            } else {
                let selected = &*selected;
                if let Some(rows) = selected.as_array() {
                    for row in rows {
                        consume(Record::Full(row))?;
                    }
                } else if selected.is_object() {
                    consume(Record::Full(selected))?;
                } else {
                    return Err("JSON root or from must select an array or object".into());
                }
            }
        } else {
            let mut input = BufReader::new(file);
            let mut line = Vec::new();
            let mut values = plan.values();
            let mut line_no = 0u64;
            loop {
                codec::check(cancel)?;
                line.clear();
                let n = (&mut input)
                    .take(codec::MAX_BYTES as u64 + 1)
                    .read_until(b'\n', &mut line)
                    .map_err(|e| format!("cannot read {path}: {e}"))?;
                if n == 0 {
                    break;
                }
                line_no = line_no.checked_add(1).ok_or("line count overflow")?;
                if n > codec::MAX_BYTES {
                    return Err(format!("{path}: line {line_no} exceeds 16 MiB"));
                }
                let bytes = if line_no == 1 {
                    line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
                } else {
                    &line
                };
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if crate::extract::has_reserved_key(bytes) {
                    return Err(format!(
                        "{path}: reserved JSON object key at line {line_no}"
                    ));
                }
                if full_record {
                    let row: Value = serde_json::from_slice(bytes)
                        .map_err(|e| format!("{path}: invalid JSONL at line {line_no}: {e}"))?;
                    consume(Record::Full(&row))?;
                } else {
                    plan.parse(bytes, &mut values)
                        .map_err(|e| format!("{path}: invalid JSONL at line {line_no}: {e}"))?;
                    consume(Record::Fields(&plan, &values))?;
                }
            }
        }
    }
    let mut cases = results.cases.into_iter();
    let mut items = Vec::new();
    for path in req.files {
        let mut values: Vec<Value> = (0..filters.len())
            .map(|_| {
                cases
                    .next()
                    .unwrap()
                    .finish(select.is_some(), group.is_some())
            })
            .collect();
        let mut value = if multiple {
            Value::Object(serde_json::Map::from_iter([(
                "cases".into(),
                Value::Array(values),
            )]))
        } else {
            values.remove(0)
        };
        if count > filters.len() {
            value["path"] = path.into();
        }
        items.push(value);
    }
    let result = if items.len() == 1 {
        items.remove(0)
    } else {
        Value::Object(serde_json::Map::from_iter([(
            "items".into(),
            Value::Array(items),
        )]))
    };
    debug_assert_eq!(encoded_size(&result), Some(results.used));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs, sync::atomic::Ordering};

    #[test]
    fn object_entries_reuse_query_and_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("a.json"),
            r#"{"layers":{"z":null,"a/b":{"size":2},"a~b":{"size":3}}}"#,
        )
        .unwrap();
        fs::write(dir.path().join("b.json"), r#"{"layers":{"b":{"size":2}}}"#).unwrap();
        let run = |args| read(&root, &args, &cancel);
        let result = run(json!({"files":["a.json","b.json"],"query":{
            "entries":true,"from":"layers","where":[{"/value/size":2},{}],
            "select":["key","/value/size"],"group":"/value/size","limit":1
        }}))
        .unwrap();
        assert_eq!(
            result["items"][0]["cases"][0]["rows"],
            json!([{"key":"a/b","/value/size":2}])
        );
        assert_eq!(result["items"][0]["cases"][1]["next"], 1);
        assert_eq!(result["items"][0]["cases"][1]["matched"], 3);
        assert_eq!(result["items"][1]["cases"][0]["matched"], 1);
        let page = run(json!({"files":["a.json"],"query":{
            "entries":true,"from":"layers","select":["key","value"],"offset":1,"limit":1
        }}))
        .unwrap();
        assert_eq!(page["rows"], json!([{"key":"a~b","value":{"size":3}}]));
        assert_eq!(page["next"], 2);
        let last = run(json!({"files":["a.json"],"query":{
            "entries":true,"from":"layers","select":["key","value"],"offset":2
        }}))
        .unwrap();
        assert_eq!(last["rows"], json!([{"key":"z","value":null}]));
        let legacy = run(json!({"files":["b.json"],"query":{
            "entries":false,"from":"layers","select":[""]
        }}))
        .unwrap();
        assert_eq!(legacy["rows"], json!([{"b":{"size":2}}]));
        fs::write(
            dir.path().join("large.json"),
            json!({"huge":"x".repeat(20_000)}).to_string(),
        )
        .unwrap();
        let small =
            run(json!({"files":["large.json"],"query":{"entries":true,"select":["key"]}})).unwrap();
        assert_eq!(small["rows"], json!([{"key":"huge"}]));
        assert!(
            run(json!({"files":["large.json"],"query":{"entries":true,"select":["value"]}}))
                .is_err()
        );
    }

    #[test]
    fn entries_rejects_non_objects_and_invalid_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("a.json"),
            r#"{"array":[],"scalar":3,"null":null}"#,
        )
        .unwrap();
        fs::write(dir.path().join("a.jsonl"), "{}\n").unwrap();
        for (file, query) in [
            ("a.json", json!({"entries":true,"from":"array"})),
            ("a.json", json!({"entries":true,"from":"scalar"})),
            ("a.json", json!({"entries":true,"from":"null"})),
            ("a.json", json!({"entries":true,"from":"missing"})),
            ("a.json", json!({"entries":"true"})),
            ("a.json", json!({"entries":null})),
            ("a.jsonl", json!({"entries":true})),
        ] {
            assert!(read(&root, &json!({"files":[file],"query":query}), &cancel).is_err());
        }
        fs::write(dir.path().join("empty.json"), "{}").unwrap();
        assert_eq!(
            read(
                &root,
                &json!({"files":["empty.json"],"query":{"entries":true,"select":["key"]}}),
                &cancel
            )
            .unwrap(),
            json!({"matched":0,"rows":[]})
        );
    }

    #[test]
    fn cases_files_pagination_and_exact_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a.ndjson"), b"\xef\xbb\xbf{\"n\":9007199254740993,\"g\":null}\r\n\r\n{\"n\":9007199254740992}\r\n{\"n\":0.1,\"g\":null}\n").unwrap();
        fs::write(
            dir.path().join("b.json"),
            r#"{"records":[{"n":1.00},{"n":2}]}"#,
        )
        .unwrap();
        let run = |args| read(&root, &args, &cancel);
        let result = run(json!({"files":["a.ndjson"],"query":{"where":[{"n":9007199254740993u64},{}],"select":["n","g"],"group":"g","limit":1}})).unwrap();
        assert_eq!(result["cases"][0]["matched"], 1);
        assert_eq!(
            result["cases"][0]["rows"][0]["n"],
            json!(9007199254740993u64)
        );
        assert_eq!(result["cases"][1]["matched"], 3);
        assert_eq!(result["cases"][1]["next"], 1);
        assert_eq!(
            result["cases"][1]["groups"],
            json!([{"missing":true,"count":1},{"value":null,"count":2}])
        );
        let result = run(
            json!({"files":["a.ndjson","b.json"],"query":{"select":[""],"offset":1,"limit":1}}),
        )
        .unwrap();
        assert_eq!(result["items"][0]["next"], 2);
        assert_eq!(result["items"][1]["matched"], 1); // root is one object
        let result = run(
            json!({"files":["b.json"],"query":{"from":"records","where":{"n":1},"select":["n"]}}),
        )
        .unwrap();
        assert_eq!(result["matched"], 1);
        cancel.store(true, Ordering::Relaxed);
        assert!(run(json!({"files":["a.ndjson"],"query":{}})).is_err());
    }

    #[test]
    fn invalid_lines_and_arguments_fail() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("x.jsonl"), "{}\n\n{bad}\n").unwrap();
        let run = |query| read(&root, &json!({"files":["x.jsonl"],"query":query}), &cancel);
        assert!(run(json!({})).unwrap_err().contains("line 3"));
        for query in [
            json!({"where":null}),
            json!({"where":[]}),
            json!({"select":[]}),
            json!({"where":{"a":[]}}),
            json!({"limit":1}),
            json!({"select":["/bad~2"]}),
            json!({"from":"records"}),
        ] {
            assert!(run(query).is_err());
        }
        fs::write(dir.path().join("x.jsonl"), "{\"g\":[]}\n").unwrap();
        assert!(run(json!({"group":"g"})).is_err());
        assert_eq!(
            run(json!({"where":{"g":"no"}})).unwrap(),
            json!({"matched":0})
        );
    }

    #[test]
    fn repeated_selection_and_response_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("x.jsonl"), "{\"a\":1}\n").unwrap();
        let result = read(
            &root,
            &json!({"files":["x.jsonl"],"query":{"select":["a","a","a"]}}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["rows"], json!([{"a":1}]));
        fs::write(
            dir.path().join("x.jsonl"),
            serde_json::to_string(&json!({"a":"x".repeat(3000)})).unwrap(),
        )
        .unwrap();
        let err = read(
            &root,
            &json!({"files":["x.jsonl"],"query":{"where":[{},{},{},{},{}],"select":[""]}}),
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("select fewer fields") || err.contains("reduce select"));
        assert!(!err.contains("groups exceed"));
    }

    #[test]
    fn decimal_is_not_an_object_in_selective_queries() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("x.jsonl"),
            "{\"a\":123.231,\"text\":\"$serde_json::private::Number\"}\n",
        )
        .unwrap();
        let run = |select: Value| {
            read(
                &root,
                &json!({"files":["x.jsonl"],"query":{
                    "where":{"/a/$serde_json::private::Number":"123.231"},"select":select
                }}),
                &cancel,
            )
            .unwrap()
        };
        assert_eq!(run(json!(["text"])), json!({"matched":0,"rows":[]}));
        assert_eq!(run(json!([""])), json!({"matched":0,"rows":[]}));
        let result = read(
            &root,
            &json!({"files":["x.jsonl"],"query":{
                "where":{"text":"$serde_json::private::Number"},"select":["text"]
            }}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["matched"], 1);
    }

    #[test]
    fn large_arguments_are_not_arbitrary_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a.jsonl"), "{\"n\":1}\n{\"n\":2}\n").unwrap();
        let files = vec!["a.jsonl"; 35];
        let result = read(
            &root,
            &json!({"files":files,"query":{"where":{"n":1},"select":["n"],"limit":1000}}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["items"].as_array().unwrap().len(), 35);
        assert_eq!(result["items"][34]["rows"], json!([{"n":1}]));
        let fields: Vec<String> = (0..40).map(|n| format!("field{n}")).collect();
        let mut filter = serde_json::Map::new();
        for field in &fields {
            filter.insert(field.clone(), json!(1));
        }
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"where":filter,"select":fields}}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["matched"], 0);
        let conditions: Vec<Value> = (0..40).map(|n| json!({"n":n})).collect();
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"where":conditions}}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["cases"].as_array().unwrap().len(), 40);
        assert_eq!(result["cases"][1]["matched"], 1);
    }

    #[test]
    fn shared_budget_preserves_first_rows_and_next() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let rows = (0..20)
            .map(|n| json!({"g":n % 2,"s":"界".repeat(350)}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(dir.path().join("a.jsonl"), &rows).unwrap();
        fs::write(dir.path().join("b.jsonl"), &rows).unwrap();
        let run = |offset| {
            read(&root, &json!({"files":["a.jsonl","b.jsonl"],"query":{
            "where":[{"g":0},{"g":1}],"select":["s"],"group":"g","limit":1000,"offset":offset
        }}), &cancel).unwrap()
        };
        let result = run(0);
        assert!(serde_json::to_vec(&result).unwrap().len() <= codec::REPLY_BYTES);
        for file in result["items"].as_array().unwrap() {
            for case in file["cases"].as_array().unwrap() {
                assert_eq!(case["matched"], 10);
                assert_eq!(case["groups"][0]["count"], 10);
                let rows = case["rows"].as_array().unwrap();
                assert!(!rows.is_empty());
                if let Some(next) = case["next"].as_u64() {
                    assert_eq!(next, rows.len() as u64);
                    assert!(
                        !run(next)["items"][0]["cases"][0]["rows"]
                            .as_array()
                            .unwrap()
                            .is_empty()
                    );
                }
            }
        }
    }

    #[test]
    fn oversized_metadata_rows_and_groups_fail_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("a.jsonl"),
            json!({"s":"界".repeat(4000)}).to_string(),
        )
        .unwrap();
        let run = |query| read(&root, &json!({"files":["a.jsonl"],"query":query}), &cancel);
        assert!(
            run(json!({"select":["s"]}))
                .unwrap_err()
                .contains("select fewer fields")
        );
        assert!(
            run(json!({"group":"s"}))
                .unwrap_err()
                .contains("omit group")
        );
        assert!(
            run(json!({"where":vec![json!({}); 2000]}))
                .unwrap_err()
                .contains("fewer files")
        );
    }

    #[test]
    fn first_row_and_cursor_can_fill_the_budget_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let base = serde_json::to_vec(&json!({"matched":0,"rows":[]}))
            .unwrap()
            .len();
        let payload = codec::REPLY_BYTES - base - NEXT_FIELD - 1 - 2 - 1; // matched grows to 11
        fs::write(
            dir.path().join("a.jsonl"),
            format!("\"{}\"\n{}", "x".repeat(payload), "0\n".repeat(10)),
        )
        .unwrap();
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"select":[""],"limit":1000}}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["matched"], 11);
        assert_eq!(result["next"], 1);
        assert_eq!(result["rows"].as_array().unwrap().len(), 1);
        assert_eq!(
            serde_json::to_vec(&result).unwrap().len(),
            codec::REPLY_BYTES
        );
    }

    #[test]
    fn multiple_file_case_wrappers_and_overlapping_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("中文.jsonl"), "{\"a\":{\"b\":1}}\n").unwrap();
        let result = read(
            &root,
            &json!({"files":vec!["中文.jsonl"; 15],"query":{
                "where":vec![json!({"/a/b":1}); 8],"select":["a","/a/b"]
            }}),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            result["items"][14]["cases"][7]["rows"][0],
            json!({"a":{"b":1},"/a/b":1})
        );
        assert!(Plan::new(["/a", "/a/b"]).overlaps());
        assert!(Plan::new(["/a/b", "/a"]).overlaps());
        assert!(!Plan::new(["/a/b", "/a/c"]).overlaps());
    }

    #[test]
    fn numeric_comparison_matches_decimal_normalization() {
        let numbers: Vec<Value> = [
            "0",
            "-0",
            "1",
            "1.00",
            "10e-1",
            "-1",
            "-1.0",
            "18446744073709551615",
            "18446744073709551616",
            "1e999999999999999999999",
            "10e9223372036854775807",
        ]
        .into_iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
        for a in &numbers {
            for b in &numbers {
                let expected = number_key(a).and_then(|a| number_key(b).map(|b| a == b));
                assert_eq!(equal(a, b), expected, "{a} versus {b}");
            }
        }
    }

    #[test]
    fn repeated_and_equivalent_index_conditions() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("a.jsonl"),
            "{\"n\":1,\"s\":\"a\\nb\"}\n{\"n\":2,\"s\":\"other\"}\n",
        )
        .unwrap();
        let filters: Value = serde_json::from_str(
            r#"[{"n":1,"s":"a\nb"},{"n":1.0,"s":"a\nb"},{"n":2,"s":"no"},{"n":1,"s":"a\nb"}]"#,
        )
        .unwrap();
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"where":filters}}),
            &cancel,
        )
        .unwrap();
        let counts: Vec<_> = result["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["matched"].as_u64().unwrap())
            .collect();
        assert_eq!(counts, [1, 1, 0, 1]);
    }

    #[test]
    fn trimming_short_rows_accounts_for_cursor_cost() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut rows = vec![
            json!({"t":0,"x":"a".repeat(100)}),
            json!({"t":0,"x":"b".repeat(100)}),
        ];
        for t in 1..15 {
            rows.push(json!({"t":t}));
            rows.push(json!({"t":t}));
        }
        rows.push(json!({"t":15,"x":"c".repeat(11122)}));
        fs::write(
            dir.path().join("a.jsonl"),
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let mut filters: Vec<_> = (1..=15).map(|t| json!({"t":t})).collect();
        filters.push(json!({"t":0}));
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"where":filters,"select":["x"]}}),
            &cancel,
        )
        .unwrap();
        assert!(serde_json::to_vec(&result).unwrap().len() <= codec::REPLY_BYTES);
        for case in &result["cases"].as_array().unwrap()[..14] {
            assert_eq!(case["rows"], json!([{}, {}]));
            assert!(case.get("next").is_none());
        }
        assert_eq!(result["cases"][15]["next"], 1);
    }

    #[test]
    fn indexed_prefix_preserves_order_and_errors() {
        let filters = vec![
            Filter(vec![
                ("/status".into(), json!("open")),
                ("/z".into(), json!(1)),
                ("/tail".into(), json!(2)),
            ]),
            Filter(vec![
                ("/status".into(), json!("open")),
                ("/z".into(), json!(2)),
                ("/tail".into(), json!(3)),
            ]),
            Filter(vec![
                ("/status".into(), json!("open")),
                ("/z".into(), json!(1.0)),
                ("/tail".into(), json!(4)),
            ]),
        ];
        let index = FilterIndex::new(&filters).unwrap();
        assert_eq!(index.path, "/z");
        for text in [
            r#"{"status":"open","z":1,"tail":4}"#,
            r#"{"status":"closed","z":1e999999999999999999999}"#,
            r#"{"status":"open","z":1e999999999999999999999}"#,
            r#"{"status":"open","z":2,"tail":1e999999999999999999999}"#,
            r#"{"status":"open","z":null}"#,
        ] {
            let value: Value = serde_json::from_str(text).unwrap();
            let row = Record::Full(&value);
            let ordinary = || -> Result<Vec<usize>, String> {
                let mut found = Vec::new();
                for (i, filter) in filters.iter().enumerate() {
                    if filter.matches(row)? {
                        found.push(i);
                    }
                }
                Ok(found)
            };
            let mut found = Vec::new();
            let dispatched = index.dispatch(row, &filters, |i| {
                found.push(i);
                Ok(())
            });
            let actual = match dispatched {
                Ok(true) => Ok(found),
                Ok(false) => ordinary(),
                Err(e) => Err(e),
            };
            assert_eq!(actual, ordinary(), "{text}");
        }
        let uneven = vec![Filter(vec![]), Filter(vec![("/z".into(), json!(1))])];
        assert!(FilterIndex::new(&uneven).is_none());
        let identical = vec![Filter(vec![]), Filter(vec![])];
        assert!(FilterIndex::new(&identical).is_none());
    }

    #[test]
    fn later_short_rows_are_cheaper_than_a_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut rows: Vec<Value> = (1..=14).map(|t| json!({"t":t})).collect();
        rows.push(json!({"t":0,"x":"a".repeat(11241)}));
        rows.extend((0..12).map(|_| json!({"t":0,"x":""})));
        rows.push(json!({"t":0,"x":"1234567890"}));
        rows.extend((1..=14).map(|t| json!({"t":t})));
        fs::write(
            dir.path().join("a.jsonl"),
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let filters: Vec<_> = (1..=14).chain([0]).map(|t| json!({"t":t})).collect();
        let result = read(
            &root,
            &json!({"files":["a.jsonl"],"query":{"where":filters,"select":["x"]}}),
            &cancel,
        )
        .unwrap();
        assert!(serde_json::to_vec(&result).unwrap().len() <= codec::REPLY_BYTES);
        for case in &result["cases"].as_array().unwrap()[..14] {
            assert_eq!(case["rows"], json!([{}, {}]));
            assert!(case.get("next").is_none());
        }
        let last = &result["cases"][14];
        let returned = last["rows"].as_array().unwrap().len();
        assert!(returned > 1);
        assert_eq!(last["next"], returned as u64);
        assert_eq!(last["matched"], 14);
    }
}

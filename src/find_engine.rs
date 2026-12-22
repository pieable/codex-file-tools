use super::*;
use serde_json::json;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "path_rank.rs"]
mod path_rank;

fn parse_hidden(value: Option<Value>) -> Result<Hidden, String> {
    match value {
        None => Ok(Hidden::Default),
        Some(Value::Bool(b)) => Ok(b.into()),
        Some(Value::String(s)) if s == "windows" => {
            if cfg!(windows) {
                Ok(Hidden::Windows)
            } else {
                Err("hidden: windows requires Windows".into())
            }
        }
        _ => Err("invalid hidden".into()),
    }
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Query {
    path: Option<String>,
    pattern: Option<String>,
    fuzzy: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    depth: Option<usize>,
    min_depth: Option<usize>,
    sort: Option<String>,
    order: Option<String>,
    exclude: Option<String>,
    name_regex: Option<String>,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    group_by: Option<String>,
    limit_per_group: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
    out: Option<String>,
}
fn parse_query(value: &Value) -> Result<Query, String> {
    if value
        .as_object()
        .is_none_or(|obj| obj.values().any(Value::is_null))
    {
        return Err("find query must be an object without null options".into());
    }
    Query::deserialize(value).map_err(|_| "invalid find arguments".into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Path,
    Name,
    Size,
    Modified,
    Walk,
    Relevance,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Type {
    File,
    Dir,
    Any,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Parent,
    Extension,
}
struct Spec {
    base: PathBuf,
    pattern: Option<Matcher>,
    fuzzy: Option<path_rank::Query>,
    exclude: Option<Matcher>,
    name_regex: Option<regex::Regex>,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    kind: Type,
    depth: Option<usize>,
    min: usize,
    sort: Sort,
    desc: bool,
    group: Option<Group>,
    per_group: Option<usize>,
    summary: bool,
    stat: bool,
    names: bool,
    offset: usize,
    limit: usize,
    hidden: Hidden,
    no_ignore: bool,
    shallow: bool,
}
impl Spec {
    fn new(q: Query, base: PathBuf, hidden: Hidden, no_ignore: bool) -> Result<Self, String> {
        validate_page(q.limit)?;
        let pattern = q.pattern.as_deref().map(Matcher::new).transpose()?;
        let fuzzy = q.fuzzy.as_deref().map(path_rank::Query::new).transpose()?;
        let exclude = q.exclude.as_deref().map(Matcher::new).transpose()?;
        let name_regex = q
            .name_regex
            .as_deref()
            .map(|r| {
                pattern_ok(r)?;
                regex::RegexBuilder::new(r)
                    .case_insensitive(cfg!(windows))
                    .build()
                    .map_err(|e| format!("invalid name_regex: {e}"))
            })
            .transpose()?;
        if q.min_bytes.zip(q.max_bytes).is_some_and(|(a, b)| a > b) {
            return Err("min_bytes must not exceed max_bytes".into());
        }
        if q.since_ms.zip(q.until_ms).is_some_and(|(a, b)| a >= b) {
            return Err("since_ms must precede until_ms".into());
        }
        let sort = match q.sort.as_deref() {
            None if fuzzy.is_some() => Sort::Relevance,
            None if q.order.is_some() => Sort::Path,
            None => Sort::Walk,
            Some("path") => Sort::Path,
            Some("name") => Sort::Name,
            Some("size") => Sort::Size,
            Some("modified") => Sort::Modified,
            _ => return Err("invalid find sort".into()),
        };
        let desc = match q.order.as_deref() {
            None => matches!(sort, Sort::Size | Sort::Modified),
            Some("asc") => false,
            Some("desc") => true,
            _ => return Err("invalid find order".into()),
        };
        let summary = q.out.as_deref() == Some("summary");
        let stat = q.out.as_deref() == Some("stat");
        let names = q.out.as_deref() == Some("names");
        if summary && (q.sort.is_some() || q.order.is_some() || q.limit_per_group.is_some()) {
            return Err("summary cannot be combined with sort, order or limit_per_group".into());
        }
        if !matches!(
            q.out.as_deref(),
            None | Some("data" | "stat" | "summary" | "names")
        ) {
            return Err("invalid find out".into());
        }
        let group = match q.group_by.as_deref() {
            None => None,
            Some("parent") => Some(Group::Parent),
            Some("extension") => Some(Group::Extension),
            _ => return Err("invalid find group_by".into()),
        };
        if names && group.is_some() {
            return Err("out names cannot be combined with group_by".into());
        }
        if q.limit_per_group.is_some_and(|n| n == 0)
            || (q.limit_per_group.is_some() && group.is_none())
        {
            return Err("limit_per_group requires group_by and must be positive".into());
        }
        let kind = match q.kind.as_deref() {
            None if sort == Sort::Size
                || (summary && fuzzy.is_none())
                || pattern.is_some()
                || q.min_bytes.is_some()
                || q.max_bytes.is_some() =>
            {
                Type::File
            }
            None => Type::Any,
            Some("file") => Type::File,
            Some("dir") => Type::Dir,
            Some("any") => Type::Any,
            _ => return Err("invalid find type".into()),
        };
        if sort == Sort::Size && kind != Type::File {
            return Err("size sort requires file type".into());
        }
        if (q.min_bytes.is_some() || q.max_bytes.is_some()) && kind != Type::File {
            return Err("byte filters require file type".into());
        }
        let min = q.min_depth.unwrap_or(1);
        let depth = q.depth.or_else(|| {
            if pattern.is_none() && fuzzy.is_none() {
                Some(min.max(1))
            } else {
                None
            }
        });
        if min == 0 || depth.is_some_and(|d| d < min) {
            return Err(
                "depth and min_depth must be positive and min_depth must not exceed depth".into(),
            );
        }
        let shallow = pattern.is_none() && fuzzy.is_none() && depth == Some(1);
        Ok(Self {
            base,
            pattern,
            fuzzy,
            exclude,
            name_regex,
            min_bytes: q.min_bytes,
            max_bytes: q.max_bytes,
            since_ms: q.since_ms,
            until_ms: q.until_ms,
            kind,
            depth,
            min,
            sort,
            desc,
            group,
            per_group: q.limit_per_group,
            summary,
            stat,
            names,
            offset: q.offset,
            limit: q.limit,
            hidden,
            no_ignore,
            shallow,
        })
    }
    fn wants(&self, p: &Path, dir: bool, depth: usize) -> bool {
        if depth < self.min || self.depth.is_some_and(|d| depth > d) {
            return false;
        }
        if self.shallow
            && p.file_name().is_some_and(|n| {
                self.hidden == Hidden::Default && n.to_string_lossy().starts_with('.')
            })
        {
            return false;
        }
        if self.excluded(p) {
            return false;
        }
        if self
            .name_regex
            .as_ref()
            .is_some_and(|r| !r.is_match(&p.file_name().unwrap_or_default().to_string_lossy()))
        {
            return false;
        }
        if !match self.kind {
            Type::File => !dir,
            Type::Dir => dir,
            Type::Any => true,
        } {
            return false;
        }
        self.pattern
            .as_ref()
            .is_none_or(|g| g.matches(p, &self.base))
    }
    fn parent_wanted(&self, p: &Path, dir: bool, d: usize) -> bool {
        self.group == Some(Group::Parent)
            && dir
            && d.saturating_add(1) >= self.min
            && self.depth.is_none_or(|max| d < max)
            && !self.excluded(p)
    }
    fn matches_metadata(&self, p: &Path, m: &Metadata) -> Result<bool, String> {
        if self.min_bytes.is_some_and(|n| m.len() < n)
            || self.max_bytes.is_some_and(|n| m.len() > n)
        {
            return Ok(false);
        }
        if self.since_ms.is_some() || self.until_ms.is_some() {
            let t = m
                .modified()
                .map_err(|_| format!("{}: cannot inspect modification time", p.display()))?;
            let nanos = match t.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(e) => -(e.duration().as_nanos() as i128),
            };
            if self
                .since_ms
                .is_some_and(|n| nanos < i128::from(n) * 1_000_000)
                || self
                    .until_ms
                    .is_some_and(|n| nanos >= i128::from(n) * 1_000_000)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn excluded(&self, p: &Path) -> bool {
        self.exclude.as_ref().is_some_and(|g| {
            p.ancestors()
                .take_while(|a| *a != self.base)
                .any(|a| g.matches(a, &self.base))
        })
    }
}
fn resolve_base(root: &Root, path: &str) -> Result<PathBuf, String> {
    let (base, dir) = target(root, path)?;
    if !dir {
        return Err("find path must be a directory".into());
    }
    Ok(base)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Walk(usize),
    Text(String),
    Size(u64),
    Time(SystemTime),
    Relevance(path_rank::Rank),
}
struct Row {
    path: PathBuf,
    label: String,
    meta: Metadata,
    key: Key,
    desc: bool,
}
impl PartialEq for Row {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Row {}
impl PartialOrd for Row {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Row {
    fn cmp(&self, other: &Self) -> Ordering {
        let k = self.key.cmp(&other.key);
        (if self.desc { k.reverse() } else { k }).then_with(|| self.path.cmp(&other.path))
    }
}
#[derive(Default)]
struct Bucket {
    count: u64,
    bytes: u64,
    rows: BinaryHeap<Row>,
}
struct Acc {
    all: BTreeMap<String, Bucket>,
    count: u64,
    bytes: u64,
    retained: usize,
    keys: BTreeSet<String>,
    skipped: usize,
    budget: usize,
}
impl Acc {
    fn new(budget: usize) -> Self {
        Self {
            all: BTreeMap::new(),
            count: 0,
            bytes: 0,
            retained: 0,
            keys: BTreeSet::new(),
            skipped: 0,
            budget,
        }
    }
    fn bucket(&mut self, s: &Spec, key: String) -> Option<&mut Bucket> {
        if s.group.is_some() && !self.all.contains_key(&key) {
            let cap = s
                .offset
                .saturating_add(s.limit.min(self.budget))
                .saturating_add(1);
            if self.all.len() >= cap {
                if self
                    .all
                    .last_key_value()
                    .is_some_and(|(last, _)| *last < key)
                {
                    return None;
                }
                if let Some((last, bucket)) = self.all.pop_last() {
                    self.retained -= bucket.rows.len();
                    self.keys.remove(&last);
                }
            }
        }
        Some(self.all.entry(key).or_default())
    }
    fn add(
        &mut self,
        s: &Spec,
        p: &Path,
        m: &Metadata,
        label: &str,
        parent: Option<&str>,
        rank: Option<path_rank::Rank>,
    ) -> Result<(), String> {
        let key = match s.group {
            Some(Group::Parent) => parent.expect("parent group label").to_owned(),
            Some(Group::Extension) => p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default(),
            None => String::new(),
        };
        let n = self.count as usize;
        self.count = self.count.checked_add(1).ok_or("find count overflow")?;
        let count = self.count;
        let budget = self.budget;
        let bytes = if m.is_file() { m.len() } else { 0 };
        self.bytes = self.bytes.checked_add(bytes).ok_or("find bytes overflow")?;
        let Some(bucket) = self.bucket(s, key.clone()) else {
            return Ok(());
        };
        bucket.count = bucket.count.checked_add(1).ok_or("find count overflow")?;
        bucket.bytes = bucket
            .bytes
            .checked_add(bytes)
            .ok_or("find bytes overflow")?;
        if s.summary {
            return Ok(());
        }
        let streaming = s.sort == Sort::Walk && s.group.is_none();
        if streaming && count <= s.offset as u64 {
            self.skipped += 1;
            return Ok(());
        }
        let cap = (if streaming { 0 } else { s.offset })
            .saturating_add(s.limit.min(budget))
            .saturating_add(1)
            .min(s.per_group.unwrap_or(usize::MAX));
        if cap == 0 {
            return Ok(());
        }
        let label = label.to_owned();
        let sort_key = match s.sort {
            Sort::Relevance => Key::Relevance(rank.expect("relevance requires a fuzzy match")),
            Sort::Walk => Key::Walk(n),
            Sort::Path => Key::Text(label.clone()),
            Sort::Name => Key::Text(
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            Sort::Size => Key::Size(bytes),
            Sort::Modified => Key::Time(
                m.modified()
                    .map_err(|_| format!("{label}: cannot inspect modification time"))?,
            ),
        };
        let row = Row {
            path: p.to_path_buf(),
            label,
            meta: m.clone(),
            key: sort_key,
            desc: s.desc,
        };
        let before = bucket.rows.len();
        if bucket.rows.len() < cap {
            bucket.rows.push(row);
        } else if bucket.rows.peek().is_some_and(|worst| row < *worst) {
            bucket.rows.pop();
            bucket.rows.push(row);
        }
        if bucket.rows.len() > before {
            self.retained += 1;
            self.keys.insert(key);
        }
        let total_cap = (if streaming { 0 } else { s.offset })
            .saturating_add(s.limit.min(self.budget))
            .saturating_add(1);
        while self.retained > total_cap {
            let key = self.keys.last().expect("retained row").clone();
            let rows = &mut self.all.get_mut(&key).unwrap().rows;
            rows.pop();
            self.retained -= 1;
            if rows.is_empty() {
                self.keys.remove(&key);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! { static WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn visited() {
    #[cfg(test)]
    WALKS.with(|n| n.set(n.get() + 1));
}

pub(super) struct Scan<'a> {
    pub(super) root: &'a Root,
    pub(super) base: &'a Path,
    pub(super) recursive: bool,
    pub(super) hidden: Hidden,
    pub(super) no_ignore: bool,
    pub(super) depth: Option<usize>,
    pub(super) exclusions: Option<Vec<Matcher>>,
    pub(super) cancel: &'a AtomicBool,
}
fn resolve_entry(
    root: &Root,
    base: &Path,
    entry: &ignore::DirEntry,
    warnings: &mut Warnings,
) -> Option<(PathBuf, Metadata)> {
    #[cfg(windows)]
    {
        let result = entry
            .metadata()
            .map_err(|e| e.to_string())
            .and_then(|meta| root.resolve_enumerated_entry(entry.path(), base, meta));
        match result {
            Ok(pair) => Some(pair),
            Err(e) if e == "links and junctions forbidden" => None,
            Err(e) => {
                warnings.add(format!("{}: {e}", root.label(entry.path())));
                None
            }
        }
    }
    #[cfg(not(windows))]
    {
        resolved(root, base, entry.path(), Kind::Entry, warnings)
    }
}
pub(super) fn scan<T>(
    config: Scan<'_>,
    mut wanted: impl FnMut(&Path, bool, usize) -> Option<T>,
    mut accept: impl FnMut(&Path, &Metadata, T) -> Result<bool, String>,
) -> Result<Warnings, String> {
    let Scan {
        root,
        base,
        recursive,
        hidden,
        no_ignore,
        depth,
        exclusions,
        cancel,
    } = config;
    let mut warnings = Warnings::default();
    visited();
    if recursive {
        let (entries, errors) = walk(base, hidden, no_ignore, false, depth, exclusions);
        for entry in entries {
            codec::check(cancel)?;
            match entry {
                Ok(e) => {
                    entry_error(&e, &mut warnings);
                    if e.path() == base {
                        continue;
                    }
                    let Some(kind) = e.file_type() else {
                        continue;
                    };
                    if !kind.is_file() && !kind.is_dir() {
                        continue;
                    }
                    let d = e
                        .path()
                        .strip_prefix(base)
                        .unwrap_or(e.path())
                        .components()
                        .count();
                    let Some(selection) = wanted(e.path(), kind.is_dir(), d) else {
                        continue;
                    };
                    if let Some((p, m)) = resolve_entry(root, base, &e, &mut warnings)
                        && !(hidden == Hidden::Windows && windows_hidden(&m))
                        && !accept(&p, &m, selection)?
                    {
                        break;
                    }
                }
                Err(e) => warnings.add(e.to_string().chars().take(300).collect()),
            }
        }
        warnings.merge(&errors.lock().unwrap());
    } else {
        let mut b = WalkBuilder::new(base);
        b.standard_filters(false)
            .max_depth(Some(1))
            .follow_links(false)
            .sort_by_file_path(|a, b| a.cmp(b));
        for entry in b.build() {
            codec::check(cancel)?;
            match entry {
                Ok(e) if e.path() != base => {
                    let name = e.file_name().to_string_lossy();
                    if name.eq_ignore_ascii_case(".git")
                        || (hidden == Hidden::Default && name.starts_with('.'))
                    {
                        continue;
                    }
                    let Some(kind) = e.file_type() else {
                        continue;
                    };
                    if !kind.is_file() && !kind.is_dir() {
                        continue;
                    }
                    let Some(selection) = wanted(e.path(), kind.is_dir(), 1) else {
                        continue;
                    };
                    if let Some((p, m)) = resolve_entry(root, base, &e, &mut warnings)
                        && !(hidden == Hidden::Windows && windows_hidden(&m))
                        && !accept(&p, &m, selection)?
                    {
                        break;
                    }
                }
                Ok(_) => (),
                Err(e) => warnings.add(e.to_string().chars().take(300).collect()),
            }
        }
    }
    Ok(warnings)
}

fn dispatch(
    root: &Root,
    specs: &[Spec],
    cancel: &AtomicBool,
    budget: usize,
) -> Result<Vec<Acc>, String> {
    let mut acc: Vec<_> = specs.iter().map(|_| Acc::new(budget)).collect();
    let done: Vec<_> = specs.iter().map(|_| Cell::new(false)).collect();
    let visible: Vec<_> = specs.iter().map(|_| Cell::new(12usize)).collect();
    let mut roots: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (i, s) in specs.iter().enumerate() {
        roots.entry(s.base.clone()).or_default().push(i);
    }
    for (base, ids) in roots {
        let first = &specs[ids[0]];
        for &i in &ids {
            if specs[i].group == Some(Group::Parent) && specs[i].min <= 1 {
                acc[i].all.entry(root.label(&base)).or_default();
            }
        }
        // A shallow listing intentionally ignores ignore files. Share each visibility policy.
        for shallow in [false, true] {
            let active: Vec<_> = ids
                .iter()
                .copied()
                .filter(|&i| {
                    if first.hidden == Hidden::All && first.no_ignore {
                        !shallow
                    } else {
                        specs[i].shallow == shallow
                    }
                })
                .collect();
            if active.is_empty() {
                continue;
            }
            let depth = if shallow {
                Some(1)
            } else if active.iter().any(|&i| specs[i].depth.is_none()) {
                None
            } else {
                active.iter().filter_map(|&i| specs[i].depth).max()
            };
            let exclusions = active
                .iter()
                .map(|&i| specs[i].exclude.clone())
                .collect::<Option<Vec<_>>>();
            let warnings = scan(
                Scan {
                    root,
                    base: &base,
                    recursive: !shallow,
                    hidden: first.hidden,
                    no_ignore: first.no_ignore,
                    depth,
                    exclusions,
                    cancel,
                },
                |p, dir, d| {
                    let selected: Vec<_> = active
                        .iter()
                        .copied()
                        .filter_map(|i| {
                            if done[i].get() {
                                return None;
                            }
                            let matches = if specs[i].wants(p, dir, d) {
                                match &specs[i].fuzzy {
                                    Some(query) => query
                                        .rank(p.strip_prefix(&specs[i].base).unwrap_or(p))
                                        .map(Some),
                                    None => Some(None),
                                }
                            } else {
                                None
                            };
                            let parent = specs[i].parent_wanted(p, dir, d);
                            (matches.is_some() || parent).then_some((i, matches, parent))
                        })
                        .collect();
                    (!selected.is_empty()).then_some(selected)
                },
                |p, m, selected| {
                    let label = root.label(p);
                    let parent_label = selected
                        .iter()
                        .any(|(i, _, _)| specs[*i].group == Some(Group::Parent))
                        .then(|| root.label(p.parent().unwrap_or(&base)));
                    for (i, matches, parent) in selected {
                        let s = &specs[i];
                        if parent {
                            acc[i].bucket(s, label.clone());
                        }
                        if let Some(rank) = matches
                            && s.matches_metadata(p, m)?
                        {
                            let before = acc[i].count;
                            acc[i].add(s, p, m, &label, parent_label.as_deref(), rank)?;
                            if s.sort == Sort::Walk && s.group.is_none() && !s.summary {
                                if before >= s.offset as u64 {
                                    let value = plain_value(s, p, m, &label)?;
                                    let comma = usize::from(before > s.offset as u64);
                                    visible[i].set(visible[i].get().saturating_add(
                                        serde_json::to_vec(&value).unwrap().len() + comma,
                                    ));
                                }
                                if acc[i].count > (s.offset as u64).saturating_add(s.limit as u64)
                                    || visible[i].get().saturating_add(32) > codec::REPLY_BYTES
                                {
                                    done[i].set(true);
                                }
                            }
                        }
                    }
                    Ok(!active.iter().all(|&i| done[i].get()))
                },
            )?;
            if warnings.count > 0 {
                return Err(warnings.incomplete());
            }
        }
    }
    Ok(acc)
}

fn plain_value(s: &Spec, path: &Path, meta: &Metadata, label: &str) -> Result<Value, String> {
    if s.stat {
        return crate::stat::info(label, meta);
    }
    if s.names {
        let rel = path
            .strip_prefix(&s.base)
            .map_err(|_| "invalid relative result")?;
        let mut name = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if meta.is_dir() {
            name.push('/');
        }
        return Ok(name.into());
    }
    if meta.is_dir() {
        Ok(json!({"path":label,"dir":true}))
    } else {
        Ok(json!({"path":label}))
    }
}
fn row_value(s: &Spec, row: &Row, grouped: bool) -> Result<Value, String> {
    if s.stat {
        crate::fsroot::canonical_without_links(&row.path)
            .map_err(|e| format!("{}: canonical verification failed: {e}", row.label))?;
    }
    if !grouped || s.stat {
        return plain_value(s, &row.path, &row.meta, &row.label);
    }
    let mut label = if s.group == Some(Group::Parent) {
        row.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        row.label.clone()
    };
    if row.meta.is_dir() {
        label.push('/');
    }
    Ok(label.into())
}

// Render in units of displayed rows. Empty groups and summary groups each use one unit.
fn render(s: &Spec, acc: Acc, budget: usize) -> Result<Value, String> {
    let grouped = s.group.is_some();
    if !grouped && s.summary {
        return Ok(json!({"count":acc.count,"bytes":acc.bytes}));
    }
    let mut output = if grouped && s.summary {
        json!({"groups":[],"count":acc.count,"bytes":acc.bytes})
    } else if grouped {
        json!({"groups":[]})
    } else {
        json!({"items":[]})
    };
    let mut bytes = serde_json::to_vec(&output).unwrap().len();
    let mut index = acc.skipped;
    let mut shown = 0usize;
    let mut more = false;
    for (key, bucket) in acc.all {
        let rows = bucket.rows.into_sorted_vec();
        let units = if s.summary || (grouped && rows.is_empty()) {
            1
        } else {
            rows.len()
        };
        for j in 0..units {
            if index < s.offset {
                index += 1;
                continue;
            }
            if shown >= s.limit {
                more = true;
                break;
            }
            let item = if !s.summary && j < rows.len() {
                Some(row_value(s, &rows[j], grouped)?)
            } else {
                None
            };
            let new_group = grouped
                && output["groups"]
                    .as_array()
                    .unwrap()
                    .last()
                    .is_none_or(|g| g["key"] != key);
            let group = new_group.then(|| {
                let mut g = json!({"key":key,"count":bucket.count,"bytes":bucket.bytes});
                if !s.summary {
                    g["items"] = json!([]);
                }
                g
            });
            let mut extra = 0usize;
            if let Some(g) = &group {
                extra += serde_json::to_vec(g).unwrap().len();
                extra += usize::from(!output["groups"].as_array().unwrap().is_empty());
            }
            if let Some(v) = &item {
                extra += serde_json::to_vec(v).unwrap().len();
                let comma = if grouped {
                    !new_group
                        && !output["groups"].as_array().unwrap().last().unwrap()["items"]
                            .as_array()
                            .unwrap()
                            .is_empty()
                } else {
                    !output["items"].as_array().unwrap().is_empty()
                };
                extra += usize::from(comma);
            }
            if bytes.saturating_add(extra).saturating_add(32) > budget {
                if shown == 0 {
                    return Err("find result exceeds response budget; narrow the query".into());
                }
                more = true;
                break;
            }
            bytes += extra;
            if grouped {
                let groups = output["groups"].as_array_mut().unwrap();
                if let Some(group) = group {
                    groups.push(group);
                }
                if let Some(item) = item {
                    groups.last_mut().unwrap()["items"]
                        .as_array_mut()
                        .unwrap()
                        .push(item);
                }
            } else if let Some(item) = item {
                output["items"].as_array_mut().unwrap().push(item);
            }
            shown += 1;
            index += 1;
        }
        if more {
            break;
        }
    }
    if more {
        output["next"] = s.offset.saturating_add(shown).into();
    }
    Ok(output)
}

pub fn complex(args: &Value) -> bool {
    args.get("queries").is_some()
        || args.get("group_by").is_some()
        || matches!(
            args.get("out").and_then(Value::as_str),
            Some("summary" | "names")
        )
}
pub fn advanced(args: &Value) -> bool {
    args.get("hidden").is_some_and(Value::is_string)
        || [
            "fuzzy",
            "type",
            "depth",
            "min_depth",
            "sort",
            "order",
            "exclude",
            "name_regex",
            "min_bytes",
            "max_bytes",
            "since_ms",
            "until_ms",
            "limit_per_group",
        ]
        .iter()
        .any(|k| args.get(k).is_some())
}
pub(super) fn flat_page(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    output: Output,
) -> Result<(Page, Warnings), String> {
    let mut obj = args.as_object().ok_or("invalid find arguments")?.clone();
    let hidden = parse_hidden(obj.remove("hidden"))?;
    let no_ignore = obj
        .remove("no_ignore")
        .map(|v| v.as_bool().ok_or("invalid no_ignore"))
        .transpose()?
        .unwrap_or(false);
    let q = parse_query(&Value::Object(obj))?;
    let base = resolve_base(root, q.path.as_deref().unwrap_or("."))?;
    let s = Spec::new(q, base, hidden, no_ignore)?;
    if s.group.is_some() || s.summary {
        return Err("grouped find requires structured output".into());
    }
    let mut page = Page::for_output(s.offset, s.limit, output);
    if s.sort == Sort::Walk {
        let warnings = scan(
            Scan {
                root,
                base: &s.base,
                recursive: !s.shallow,
                hidden: s.hidden,
                no_ignore: s.no_ignore,
                depth: s.depth,
                exclusions: s.exclude.clone().map(|g| vec![g]),
                cancel,
            },
            |p, dir, d| s.wants(p, dir, d).then_some(()),
            |p, m, ()| {
                if !s.matches_metadata(p, m)? {
                    return Ok(true);
                }
                Ok(page.found_path(p, &root.label(p), m.clone()))
            },
        )?;
        return Ok((page, warnings));
    } else {
        let budget = if matches!(output, Output::Snapshot) {
            256 * 1024 - 256
        } else {
            codec::REPLY_BYTES
        };
        let mut acc = dispatch(root, std::slice::from_ref(&s), cancel, budget)?;
        let bucket = acc.pop().unwrap().all.remove("").unwrap_or_default();
        for row in bucket.rows.into_sorted_vec() {
            codec::check(cancel)?;
            if !page.found_path(&row.path, &row.label, row.meta) {
                break;
            }
        }
    }
    Ok((page, Warnings::default()))
}
pub fn structured(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Value, String> {
    let obj = args.as_object().ok_or("invalid find arguments")?;
    if args.get("queries").is_some() {
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "path" | "hidden" | "no_ignore" | "queries"))
        {
            return Err("invalid batch find arguments".into());
        }
        let path = obj
            .get("path")
            .map(|v| v.as_str().ok_or("invalid find path"))
            .transpose()?
            .unwrap_or(".");
        let hidden = parse_hidden(obj.get("hidden").cloned())?;
        let no_ignore = obj
            .get("no_ignore")
            .map(|v| v.as_bool().ok_or("invalid no_ignore"))
            .transpose()?
            .unwrap_or(false);
        let queries = obj["queries"]
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or("queries must be a nonempty array")?;
        let mut specs = Vec::new();
        let mut positions = Vec::new();
        let mut errors = BTreeMap::new();
        let mut bases = BTreeMap::new();
        for (i, q) in queries.iter().enumerate() {
            let query = parse_query(q).map_err(|e| format!("find query at index {i}: {e}"))?;
            let base_path = query.path.as_deref().unwrap_or(path);
            let base = bases
                .entry(base_path.to_owned())
                .or_insert_with(|| resolve_base(root, base_path))
                .clone();
            match base.and_then(|base| Spec::new(query, base, hidden, no_ignore)) {
                Ok(s) => {
                    specs.push(s);
                    positions.push(i);
                }
                Err(e) => {
                    errors.insert(i, e);
                }
            }
        }
        let acc = dispatch(root, &specs, cancel, codec::REPLY_BYTES - 96)?;
        let mut results = BTreeMap::new();
        for ((i, s), a) in positions.into_iter().zip(specs.iter()).zip(acc) {
            results.insert(i, (s, a));
        }
        let mut output = json!({"results":[]});
        let mut bytes = serde_json::to_vec(&output).unwrap().len();
        for i in 0..queries.len() {
            let result = if let Some(error) = errors.remove(&i) {
                json!({"error":error})
            } else {
                let (s, a) = results.remove(&i).expect("one result per query");
                render(s, a, codec::REPLY_BYTES - 96).unwrap_or_else(|e| json!({"error":e}))
            };
            let extra = serde_json::to_vec(&result).unwrap().len() + usize::from(i != 0);
            if bytes.saturating_add(extra).saturating_add(32) > codec::REPLY_BYTES {
                if i == 0 {
                    return Err("find query result exceeds response budget".into());
                }
                output["next_query"] = i.into();
                break;
            }
            bytes += extra;
            output["results"].as_array_mut().unwrap().push(result);
        }
        return Ok(output);
    }
    let mut q = obj.clone();
    let hidden = parse_hidden(q.remove("hidden"))?;
    let no_ignore = q
        .remove("no_ignore")
        .map(|v| v.as_bool().ok_or("invalid no_ignore"))
        .transpose()?
        .unwrap_or(false);
    let query = parse_query(&Value::Object(q))?;
    let base = resolve_base(root, query.path.as_deref().unwrap_or("."))?;
    let spec = Spec::new(query, base, hidden, no_ignore)?;
    let mut acc = dispatch(
        root,
        std::slice::from_ref(&spec),
        cancel,
        codec::REPLY_BYTES,
    )?;
    render(&spec, acc.pop().unwrap(), codec::REPLY_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_option_is_strict() {
        assert!(matches!(parse_hidden(None), Ok(Hidden::Default)));
        assert!(matches!(
            parse_hidden(Some(json!(false))),
            Ok(Hidden::Default)
        ));
        assert!(matches!(parse_hidden(Some(json!(true))), Ok(Hidden::All)));
        assert!(parse_hidden(Some(json!("other"))).is_err());
        assert!(parse_hidden(Some(json!(null))).is_err());
        #[cfg(not(windows))]
        assert!(parse_hidden(Some(json!("windows"))).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_visibility_uses_attributes_and_prunes_directories() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let dir = tempfile::tempdir().unwrap();
        for folder in ["sub", "secret"] {
            fs::create_dir(dir.path().join(folder)).unwrap();
            fs::write(dir.path().join(folder).join("inside.txt"), "x").unwrap();
        }
        for file in [".dot", "plain.txt", "hidden.txt"] {
            fs::write(dir.path().join(file), "x").unwrap();
        }
        for name in ["secret", "hidden.txt"] {
            let wide: Vec<u16> = dir
                .path()
                .join(name)
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 0x2) }, 0);
        }
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let q =
            json!({"hidden":"windows","no_ignore":true,"pattern":"*","sort":"path","out":"names"});
        let result = structured(&root, &q, &cancel).unwrap();
        assert_eq!(
            result["items"],
            json!([".dot", "plain.txt", "sub/inside.txt"])
        );
        let batch = structured(
            &root,
            &json!({"hidden":"windows","no_ignore":true,
            "queries":[{"pattern":"*","sort":"path","out":"names"},
                       {"pattern":"*","sort":"path","out":"stat"},
                       {"pattern":"*","group_by":"parent"}]}),
            &cancel,
        )
        .unwrap();
        assert_eq!(batch["results"][0], result);
        assert_eq!(batch["results"][1]["items"].as_array().unwrap().len(), 3);
        assert!(batch["results"][2]["groups"].is_array());
        let all = structured(
            &root,
            &json!({"hidden":true,"no_ignore":true,"pattern":"*","out":"names"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(all["items"].as_array().unwrap().len(), 5);
        let shallow = structured(
            &root,
            &json!({"hidden":"windows","type":"dir","out":"names"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(shallow["items"], json!(["sub/"]));
    }
    use std::fs;
    use std::sync::atomic::AtomicBool;

    fn fixture() -> (tempfile::TempDir, Root) {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in [
            ("a/one.mp4", "1234"),
            ("a/two.MP4", "12"),
            ("b/three.txt", "123"),
            ("b/nested/four.mp4", "12345"),
            (".hidden/five.mp4", "1"),
            ("empty/.keep", ""),
            (".gitignore", "b/\n"),
        ] {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        (dir, root)
    }
    #[test]
    fn common_root_is_walked_once_and_results_match_single_queries() {
        let (_dir, root) = fixture();
        let cancel = AtomicBool::new(false);
        WALKS.with(|n| n.set(0));
        let result = structured(&root, &json!({
            "hidden":true,"no_ignore":true,"queries":[
                {"type":"file","min_depth":2,"depth":2,"sort":"modified","group_by":"parent","limit_per_group":9},
                {"pattern":"*.mp4","out":"stat"},
                {"out":"summary","group_by":"extension","pattern":"*","name_regex":"^(one|two|four|five)"}
            ]
        }), &cancel).unwrap();
        WALKS.with(|n| assert_eq!(n.get(), 1));
        let first = structured(&root, &json!({"hidden":true,"no_ignore":true,
            "type":"file","min_depth":2,"depth":2,"sort":"modified","group_by":"parent","limit_per_group":9}), &cancel).unwrap();
        assert_eq!(result["results"][0], first);
        let summary = &result["results"][2];
        assert_eq!(summary["count"], 4);
        assert_eq!(summary["bytes"], 12);
    }
    #[test]
    fn filters_names_paging_and_exclusion() {
        let (_dir, root) = fixture();
        let cancel = AtomicBool::new(false);
        let value = structured(
            &root,
            &json!({"hidden":true,"no_ignore":true,"pattern":"*",
            "name_regex":"^(one|four)", "min_bytes":4, "exclude":"b",
            "sort":"size", "out":"names"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(value["items"], json!(["a/one.mp4"]));
        let args = json!({"hidden":true,"no_ignore":true,"pattern":"*.{mp4,MP4,txt}","sort":"size","out":"names","limit":2});
        let page = structured(&root, &args, &cancel).unwrap();
        assert_eq!(page["items"], json!(["b/nested/four.mp4", "a/one.mp4"]));
        let mut next = args;
        next["offset"] = page["next"].clone();
        let second = structured(&root, &next, &cancel).unwrap();
        assert_eq!(second["items"], json!(["b/three.txt", "a/two.MP4"]));
    }
    #[test]
    fn summary_empty_groups_and_invalid_queries() {
        let (_dir, root) = fixture();
        let cancel = AtomicBool::new(false);
        let result = structured(
            &root,
            &json!({"hidden":true,"no_ignore":true,
            "type":"file","pattern":"*.missing","min_depth":2,"depth":2,
            "group_by":"parent","out":"summary"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["count"], 0);
        assert_eq!(result["groups"].as_array().unwrap().len(), 4);
        for args in [
            json!({"queries":[{"pattern":null}]}),
            json!({"out":"summary","sort":"size"}),
            json!({"out":"names","group_by":"parent"}),
            json!({"type":"any","min_bytes":1}),
            json!({"min_depth":3,"depth":2}),
        ] {
            assert!(structured(&root, &args, &cancel).is_err(), "{args}");
        }
    }
    #[test]
    fn batch_path_error_does_not_hide_other_results() {
        let (_dir, root) = fixture();
        let cancel = AtomicBool::new(false);
        let result = structured(
            &root,
            &json!({"no_ignore":true,"queries":[
                {"path":"missing"}, {"path":"a","out":"names"}
            ]}),
            &cancel,
        )
        .unwrap();
        assert!(result["results"][0]["error"].is_string());
        assert_eq!(result["results"][1]["items"], json!(["one.mp4", "two.MP4"]));
    }
    #[test]
    fn mixed_depth_with_all_visibility_uses_one_walk() {
        let (_dir, root) = fixture();
        WALKS.with(|n| n.set(0));
        let result = structured(
            &root,
            &json!({"hidden":true,"no_ignore":true,"queries":[
                {"out":"names"}, {"pattern":"*","out":"names"}
            ]}),
            &AtomicBool::new(false),
        )
        .unwrap();
        WALKS.with(|n| assert_eq!(n.get(), 1));
        assert!(
            result["results"][0]["items"]
                .as_array()
                .unwrap()
                .contains(&json!("b/"))
        );
        assert!(
            result["results"][1]["items"]
                .as_array()
                .unwrap()
                .contains(&json!("b/nested/four.mp4"))
        );
    }
    #[test]
    fn snapshot_retains_more_than_a_structured_page() {
        let (_dir, root) = fixture();
        let meta = fs::metadata(root.base.join("a/one.mp4")).unwrap();
        let spec = Spec::new(
            parse_query(&json!({"sort":"name","limit":7000})).unwrap(),
            root.base.clone(),
            Hidden::All,
            true,
        )
        .unwrap();
        let mut acc = Acc::new(256 * 1024 - 256);
        for i in 0..6500 {
            let path = root.base.join(format!("{i:04}"));
            let label = root.label(&path);
            acc.add(&spec, &path, &meta, &label, None, None).unwrap();
        }
        let bucket = acc.all.remove("").unwrap();
        assert_eq!(bucket.rows.len(), 6500);
        let mut page = Page::snapshot(0, 7000);
        for row in bucket.rows.into_sorted_vec() {
            assert!(page.found_path(&row.path, &row.label, row.meta));
        }
        assert_eq!(page.rows.len(), 6500);
        assert!(!page.more);
    }
    #[test]
    fn parent_group_state_tracks_only_reachable_keys() {
        let (_dir, root) = fixture();
        let meta = fs::metadata(root.base.join("a/one.mp4")).unwrap();
        let spec = Spec::new(
            parse_query(&json!({"group_by":"parent","limit":2})).unwrap(),
            root.base.clone(),
            Hidden::All,
            true,
        )
        .unwrap();
        let mut acc = Acc::new(32);
        for i in (0..1000).rev() {
            let parent = format!("{i:04}");
            let path = root.base.join(&parent).join("file");
            let label = root.label(&path);
            acc.add(&spec, &path, &meta, &label, Some(&parent), None)
                .unwrap();
        }
        assert_eq!(acc.count, 1000);
        assert_eq!(acc.all.len(), 3);
        assert_eq!(acc.retained, 3);
        assert!(acc.all.contains_key("0000"));
    }
    #[test]
    fn byte_boundary_does_not_lose_the_next_page() {
        let dir = tempfile::tempdir().unwrap();
        let mut names: Vec<_> = (0..50)
            .map(|i| format!("{i:03}-{}", "x".repeat(226)))
            .collect();
        let target = codec::REPLY_BYTES - 32 - 3;
        let mut size = serde_json::to_vec(&json!({"items":names})).unwrap().len();
        for name in &mut names {
            let extra = (target - size).min(24);
            name.push_str(&"x".repeat(extra));
            size += extra;
        }
        assert_eq!(size, target);
        for name in &names {
            fs::write(dir.path().join(name), "").unwrap();
        }
        fs::write(dir.path().join("zzz"), "").unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let args = json!({"hidden":true,"no_ignore":true,"out":"names","limit":100});
        let result = structured(&root, &args, &cancel).unwrap();
        assert_eq!(result["items"].as_array().unwrap().len(), 50);
        assert_eq!(result["next"], 50);
        let mut next = args;
        next["offset"] = 50.into();
        assert_eq!(
            structured(&root, &next, &cancel).unwrap()["items"],
            json!(["zzz"])
        );
    }
}

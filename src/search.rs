use crate::codec;
use crate::fsroot::{Kind, Root};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[path = "find_engine.rs"]
pub mod find_engine;

const MAX_LINE: usize = 16 * 1024 * 1024;
const EXCERPT: usize = 1000;
const WARNING_BYTES: usize = 1024;
const FOOTER_BYTES: usize = 64;
const ROW_BUDGET: usize = codec::REPLY_BYTES - WARNING_BYTES - FOOTER_BYTES;
// Bound the context cache independently of the caller's numeric range.
const CONTEXT_BYTES: usize = 16 * 1024 * 1024;
const BINARY: &str = "binary file (NUL); skipped; specify encoding if this is text";
const PREFIX_BINARY: &str = "NUL in initial buffer";
const BINARY_HINT: &str = "Specify encoding if these files are text.";
fn default_limit() -> usize {
    80
}
fn default_path() -> String {
    ".".into()
}
fn default_mode() -> String {
    "grouped".into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hidden {
    Default,
    All,
    Windows,
}
impl From<bool> for Hidden {
    fn from(value: bool) -> Self {
        if value { Self::All } else { Self::Default }
    }
}
fn windows_hidden(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x2 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    #[serde(default = "default_path")]
    path: String,
    pattern: Option<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    no_ignore: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grep {
    path: Option<String>,
    paths: Option<Vec<String>>,
    max_per_file: Option<usize>,
    pattern: GrepPattern,
    glob: Option<String>,
    literal: Option<bool>,
    #[serde(default)]
    definitions: bool,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    context: Context,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    no_ignore: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
    encoding: Option<String>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum GrepPattern {
    One(String),
    Many(Vec<String>),
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Context {
    Both(usize),
    Sides([usize; 2]),
}
impl Default for Context {
    fn default() -> Self {
        Self::Both(0)
    }
}
impl Context {
    fn sides(&self) -> (usize, usize) {
        match *self {
            Self::Both(n) => (n, n),
            Self::Sides([before, after]) => (before, after),
        }
    }
}

struct SearchMatcher {
    regex: regex::Regex,
    definitions: bool,
}
impl SearchMatcher {
    fn new(a: &Grep) -> Result<Self, String> {
        let many = matches!(a.pattern, GrepPattern::Many(_));
        if (many || a.definitions) && a.literal == Some(false) {
            return Err("literal:false conflicts with pattern arrays or definitions; use a string pattern for regex search".into());
        }
        let names: &[String] = match &a.pattern {
            GrepPattern::One(s) => std::slice::from_ref(s),
            GrepPattern::Many(v) => v,
        };
        if names.is_empty() {
            return Err("pattern array must be nonempty".into());
        }
        for name in names {
            pattern_ok(name)?;
            if (many || a.literal == Some(true) || a.definitions) && name.contains(['\r', '\n']) {
                return Err("literal pattern must be within one line".into());
            }
        }
        let escaped = if many || a.literal == Some(true) || a.definitions {
            let mut result = String::new();
            for (index, name) in names.iter().enumerate() {
                if index > 0 {
                    result.push('|');
                }
                result.push_str(&regex::escape(name));
            }
            Some(result)
        } else {
            None
        };
        let pattern = if a.definitions {
            // Match complete identifiers only. This deliberately operates on one line
            // and does not attempt to resolve symbols or track multiline syntax.
            static IDENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^[\p{XID_Start}_$][\p{XID_Continue}$]*$").unwrap()
            });
            if names.iter().any(|name| !IDENT.is_match(name)) {
                return Err(
                    "definitions requires literal identifier names, without paths or punctuation"
                        .into(),
                );
            }
            format!(r"^(?:{})$", escaped.as_deref().unwrap())
        } else {
            escaped.unwrap_or_else(|| names[0].clone())
        };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(a.ignore_case)
            .size_limit(10 * 1024 * 1024)
            .build()
            .map_err(|_| "invalid or oversized regular expression")?;
        Ok(Self {
            regex,
            definitions: a.definitions,
        })
    }
    fn find(&self, text: &str) -> Option<usize> {
        if self.definitions {
            // Keep name extraction independent of the query, so a modifier cannot
            // become a match just because the requested name looks like one.
            const SYNTAX: &str = concat!(
                r"^[\t ]*",
                r"(?:(?:pub(?:\([^()\r\n]*\))?|export|default|declare|abstract|async|unsafe|const|static)[\t ]+)*",
                r"(?:(?:let|static)[\t ]+(?:mut[\t ]+)?",
                r"|(?:fn|struct|enum|trait|type|const|mod|union|def|class|interface|var)[\t ]+",
                r"|macro_rules![\t ]*|function(?:[\t ]+|[\t ]*\*[\t ]*)",
                r"|func(?:[\t ]*\([^()\r\n]*\))?[\t ]+)",
                r"(?:r#)?(?P<name>[\p{XID_Start}_$][\p{XID_Continue}$]*)",
            );
            static DECLARATION: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(SYNTAX).unwrap());
            let captures = DECLARATION.captures(text)?;
            let name = captures.name("name")?;
            self.regex.is_match(name.as_str()).then_some(name.start())
        } else {
            self.regex.find(text).map(|m| m.start())
        }
    }
}
fn validate_page(limit: usize) -> Result<(), String> {
    if limit == 0 {
        return Err("limit must be positive".into());
    }
    Ok(())
}
fn pattern_ok(s: &str) -> Result<(), String> {
    if s.is_empty() || s.chars().count() > 8192 || s.contains('\0') {
        Err("pattern must be nonempty and at most 8192 characters".into())
    } else {
        Ok(())
    }
}
#[derive(Clone)]
struct Matcher {
    glob: GlobMatcher,
    basename: bool,
}
impl Matcher {
    fn new(s: &str) -> Result<Self, String> {
        pattern_ok(s)?;
        let normalized = s.replace('\\', "/");
        let basename = !normalized.contains('/');
        let normalized = normalized.trim_start_matches("./");
        let normalized = normalized.trim_start_matches('/');
        let glob = GlobBuilder::new(normalized)
            .literal_separator(true)
            .case_insensitive(cfg!(windows))
            .build()
            .map_err(|_| "invalid glob".to_string())?
            .compile_matcher();
        Ok(Self { glob, basename })
    }
    fn matches(&self, path: &Path, base: &Path) -> bool {
        let relative = path.strip_prefix(base).unwrap_or(path);
        if self.basename {
            self.glob
                .is_match(relative.file_name().map(Path::new).unwrap_or(relative))
        } else {
            self.glob.is_match(relative)
        }
    }
}

struct Page {
    offset: usize,
    limit: usize,
    seen: usize,
    bytes: usize,
    rows: Vec<String>,
    more: bool,
    items: Option<Vec<Value>>,
    metadata: Option<Vec<(PathBuf, Metadata)>>,
    error: Option<String>,
    budget: usize,
    grouped: bool,
    last_label: Option<String>,
    omitted: usize,
    truncated: usize,
}
pub struct Hits {
    pub items: Vec<Value>,
    pub next: Option<usize>,
    pub skipped_binary: usize,
}
#[derive(Clone, Copy)]
enum Output {
    Text,
    Hits,
    Stat,
    Snapshot,
}
impl Page {
    fn for_output(offset: usize, limit: usize, output: Output) -> Self {
        match output {
            Output::Text => Self::new(offset, limit),
            Output::Hits => Self::hits(offset, limit),
            Output::Stat => Self {
                metadata: Some(Vec::new()),
                ..Self::hits(offset, limit)
            },
            Output::Snapshot => Self::snapshot(offset, limit),
        }
    }
    fn new(offset: usize, limit: usize) -> Self {
        Self {
            offset,
            limit,
            seen: 0,
            bytes: 0,
            rows: Vec::new(),
            more: false,
            items: None,
            metadata: None,
            error: None,
            budget: ROW_BUDGET,
            grouped: false,
            last_label: None,
            omitted: 0,
            truncated: 0,
        }
    }
    fn hits(offset: usize, limit: usize) -> Self {
        Self {
            items: Some(Vec::new()),
            ..Self::new(offset, limit)
        }
    }
    fn snapshot(offset: usize, limit: usize) -> Self {
        Self {
            budget: 256 * 1024 - 256,
            ..Self::new(offset, limit)
        }
    }
    fn item(&mut self, item: Value) -> bool {
        self.seen = self.seen.saturating_add(1);
        if self.seen <= self.offset {
            return true;
        }
        let size = serde_json::to_vec(&item).expect("JSON value").len() + 1;
        // Reserve room for the array delimiters and the largest possible next offset.
        const BUDGET: usize = 11_400 - 64;
        let items = self.items.as_mut().unwrap();
        if size > BUDGET && items.is_empty() {
            self.error = Some(format!(
                "result at offset {} exceeds the structured result budget; narrow the scope or use a later offset",
                self.seen - 1
            ));
            return false;
        }
        if items.len() == self.limit || self.bytes.saturating_add(size) > BUDGET {
            self.more = true;
            return false;
        }
        self.bytes += size;
        items.push(item);
        true
    }
    fn path(&mut self, label: &str, dir: bool) -> bool {
        if self.items.is_some() {
            if dir {
                return self.item(serde_json::json!({"path": label, "dir": true}));
            }
            return self.item(serde_json::json!({"path": label}));
        }
        let mut label = label.to_owned();
        if dir {
            label.push('/');
        }
        self.push(label, None, None)
    }
    fn found_path(&mut self, path: &Path, label: &str, metadata: Metadata) -> bool {
        let before = self.items.as_ref().map(Vec::len);
        let result = self.path(label, metadata.is_dir());
        if let Some(ref mut entries) = self.metadata
            && self.items.as_ref().map(Vec::len) != before
        {
            entries.push((path.to_path_buf(), metadata));
        }
        result
    }
    fn file_hit(&mut self, label: &str, line: usize, column: usize) -> bool {
        if self.items.is_some() {
            self.item(serde_json::json!({"path": label, "line": line, "column": column}))
        } else {
            self.push(label.into(), None, None)
        }
    }
    fn count(
        &mut self,
        label: &str,
        count: usize,
        first: Option<(usize, usize)>,
        at_limit: bool,
    ) -> bool {
        if self.items.is_some() {
            let (line, column) = first.expect("count has a first match");
            let mut item =
                serde_json::json!({"path": label, "count": count, "line": line, "column": column});
            if at_limit {
                item["at_limit"] = true.into();
            }
            self.item(item)
        } else {
            let prefix = if at_limit { ">=" } else { "" };
            self.push(format!("{label}: {prefix}{count}"), Some(label), None)
        }
    }
    fn finish_hits(self, warnings: &Warnings) -> Result<Hits, String> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if warnings.count > 0 {
            return Err(warnings.incomplete());
        }
        let items = self.items.unwrap();
        let next = self.more.then(|| self.offset.saturating_add(items.len()));
        Ok(Hits {
            items,
            next,
            skipped_binary: warnings.skipped_binary,
        })
    }
    // False means a subsequent page exists.
    fn push(&mut self, mut row: String, label: Option<&str>, line: Option<usize>) -> bool {
        self.seen = self.seen.saturating_add(1);
        if self.seen <= self.offset {
            return true;
        }
        let oversized = row.len().saturating_add(1) > self.budget;
        if oversized {
            // This result still occupies one offset. A shortened label is only
            // a hint, never a path that the caller can safely open.
            let label = label.unwrap_or(&row);
            let name = label
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(label);
            let mut hint = bounded_warning(name, 240);
            if let Some(n) = line {
                hint.push_str(&format!(":{n}"));
            }
            row = format!(
                "[oversized result omitted; filename/location hint: {}]",
                hint
            );
        }
        let n = row.len().saturating_add(1);
        if self.rows.len() == self.limit || self.bytes.saturating_add(n) > self.budget {
            self.more = true;
            return false;
        }
        self.bytes += n;
        self.omitted += usize::from(oversized);
        self.rows.push(row);
        if self.grouped {
            if line.is_none() || oversized {
                self.last_label = None;
            } else if self.last_label.as_deref() != label {
                self.last_label = label.map(str::to_owned);
            }
        }
        true
    }
    fn finish(mut self, warnings: &Warnings) -> Result<String, String> {
        if self.more {
            let next = self.offset.saturating_add(self.rows.len());
            self.rows.push(format!("[next offset={next}]"));
        }
        if self.rows.is_empty() {
            self.rows.push("[no results]".into());
        }
        let mut rows = self.rows.into_iter();
        let mut result = rows.next().unwrap_or_default();
        result.reserve(self.bytes.saturating_sub(result.len()) + FOOTER_BYTES);
        for row in rows {
            result.push('\n');
            result.push_str(&row);
        }
        if warnings.count > 0 {
            return Err(format!(
                "{result}\n{}",
                bounded(&warnings.incomplete(), WARNING_BYTES - 1)
            ));
        }
        if warnings.skipped_binary > 0 {
            result.push_str(&format!(
                "\n[skipped {} files with NUL in initial buffer; {BINARY_HINT}]",
                warnings.skipped_binary
            ));
        }
        Ok(result)
    }
}
fn bounded(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.saturating_sub("…".len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
fn bounded_warning(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let marker = "…[omitted]…";
    let available = max.saturating_sub(marker.len());
    let mut head = available / 2;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - (available - head);
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{marker}{}", &s[..head], &s[tail..])
}
#[derive(Default)]
struct Warnings {
    count: usize,
    skipped_binary: usize,
    examples: Vec<String>,
}
impl Warnings {
    fn incomplete(&self) -> String {
        let mut message = format!(
            "[incomplete: {} skipped or failed; {}]",
            self.count,
            self.examples.join("; ")
        );
        if self.skipped_binary > 0 {
            message.push_str(&format!(
                " [skipped {} files with NUL in initial buffer; {BINARY_HINT}]",
                self.skipped_binary
            ));
        }
        bounded(&message, WARNING_BYTES)
    }
    fn add(&mut self, msg: String) {
        self.count += 1;
        if self.examples.len() < 5 {
            self.examples.push(bounded_warning(&msg, 160));
        }
    }
    fn merge(&mut self, other: &Warnings) {
        self.count += other.count;
        self.skipped_binary += other.skipped_binary;
        for example in &other.examples {
            if self.examples.len() == 5 {
                break;
            }
            self.examples.push(example.clone());
        }
    }
}
fn target(root: &Root, path: &str) -> Result<(PathBuf, bool), String> {
    let p = root.resolve(path, Kind::Entry)?;
    Ok((p.clone(), p.is_dir()))
}
fn scope_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}
#[derive(Default)]
struct Scopes {
    roots: Vec<(PathBuf, bool)>,
    by_path: HashMap<PathBuf, Vec<usize>>,
    overlaps: Vec<bool>,
}
// Find intersecting roots by looking up ancestors. Most batches contain
// unrelated directories and need no per-file deduplication at all.
fn overlapping_scopes(targets: &[(PathBuf, bool)], cancel: &AtomicBool) -> Result<Scopes, String> {
    let mut scopes = Scopes::default();
    for (i, (path, dir)) in targets.iter().enumerate() {
        codec::check(cancel)?;
        let key = scope_key(path);
        scopes.by_path.entry(key.clone()).or_default().push(i);
        scopes.roots.push((key, *dir));
    }
    scopes.overlaps.resize(targets.len(), false);
    for (i, (key, _)) in scopes.roots.iter().enumerate() {
        codec::check(cancel)?;
        for ancestor in key.ancestors() {
            if let Some(j) = scopes.by_path.get(ancestor).and_then(|indices| {
                indices
                    .iter()
                    .copied()
                    .find(|&j| j != i && (ancestor == key || scopes.roots[j].1))
            }) {
                scopes.overlaps[i] = true;
                scopes.overlaps[j] = true;
                break;
            }
        }
    }
    Ok(scopes)
}
fn first_in_overlap(
    path: &Path,
    index: usize,
    scopes: &Scopes,
    visited: &mut HashSet<PathBuf>,
) -> bool {
    if !scopes.overlaps.get(index).copied().unwrap_or(false) {
        return true;
    }
    let key = scope_key(path);
    let shared = key.ancestors().any(|ancestor| {
        scopes.by_path.get(ancestor).is_some_and(|indices| {
            indices
                .iter()
                .any(|&i| i != index && (ancestor == key || scopes.roots[i].1))
        })
    });
    if shared { visited.insert(key) } else { true }
}
fn same_scope(_root: &Root, base: &Path, path: &Path) -> bool {
    path.starts_with(base)
}
fn walk(
    base: &Path,
    hidden: Hidden,
    no_ignore: bool,
    verify_on_open: bool,
    max_depth: Option<usize>,
    exclusions: Option<Vec<Matcher>>,
) -> (ignore::Walk, Arc<Mutex<Warnings>>) {
    walk_roots(
        vec![base.to_path_buf()],
        hidden,
        no_ignore,
        verify_on_open,
        max_depth,
        exclusions,
    )
}
fn walk_roots(
    roots: Vec<PathBuf>,
    hidden: Hidden,
    no_ignore: bool,
    verify_on_open: bool,
    max_depth: Option<usize>,
    exclusions: Option<Vec<Matcher>>,
) -> (ignore::Walk, Arc<Mutex<Warnings>>) {
    let single_root = (roots.len() == 1).then(|| roots[0].clone());
    let selected: HashSet<PathBuf> = roots.iter().cloned().collect();
    let errors = Arc::new(Mutex::new(Warnings::default()));
    let on_error = Arc::clone(&errors);
    let mut b = WalkBuilder::from_iter(&roots);
    b.max_depth(max_depth)
        .hidden(hidden == Hidden::Default)
        .ignore(!no_ignore)
        .git_ignore(!no_ignore)
        .git_global(!no_ignore)
        .git_exclude(!no_ignore)
        // Parent ignore files apply when starting at a subdirectory. An explicit
        // file is scanned directly and is not subject to ignore rules.
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            let selected = match single_root.as_deref() {
                Some(root) => root,
                None => match e.path().ancestors().find(|p| selected.contains(*p)) {
                    Some(root) => root,
                    None => return false,
                },
            };
            if e.path() != selected
                && exclusions
                    .as_ref()
                    .is_some_and(|gs| gs.iter().all(|g| g.matches(e.path(), selected)))
            {
                return false;
            }
            if e.path() != selected && e.file_name().to_string_lossy().eq_ignore_ascii_case(".git")
            {
                return false;
            }
            if !e.path().starts_with(selected) {
                return false;
            }
            if e.file_type().is_some_and(|t| t.is_dir()) {
                #[cfg(windows)]
                // Windows walkdir retains enumeration metadata. When files are
                // opened through Root::open_read, the live handle also verifies
                // the final path. Find returns paths without that check.
                let metadata = if verify_on_open || hidden == Hidden::Windows {
                    e.metadata().map_err(std::io::Error::other)
                } else {
                    std::fs::symlink_metadata(e.path())
                };
                #[cfg(not(windows))]
                let metadata = {
                    let _ = verify_on_open;
                    std::fs::symlink_metadata(e.path())
                };
                match metadata {
                    Ok(m) => {
                        if hidden == Hidden::Windows && e.path() != selected && windows_hidden(&m) {
                            return false;
                        }
                        if m.file_type().is_symlink() {
                            return false;
                        }
                        #[cfg(windows)]
                        {
                            use std::os::windows::fs::MetadataExt;
                            if m.file_attributes() & 0x400 != 0 {
                                return false;
                            }
                        }
                    }
                    Err(err) => {
                        on_error
                            .lock()
                            .unwrap()
                            .add(format!("{}: {err}", e.path().display()));
                        return false;
                    }
                }
            }
            true
        });
    (b.build(), errors)
}
#[cfg(not(windows))]
fn resolved(
    root: &Root,
    base: &Path,
    path: &Path,
    kind: Kind,
    warnings: &mut Warnings,
) -> Option<(PathBuf, Metadata)> {
    if !same_scope(root, base, path) {
        return None;
    }
    if path.to_str().is_none() {
        warnings.add("path has invalid Unicode".into());
        return None;
    }
    match root.resolve_walk_entry(path, base, kind) {
        Ok(p) => Some(p),
        // Links and junctions are deliberately excluded from traversal.
        Err(e) if e == "links and junctions forbidden" => None,
        Err(e) => {
            warnings.add(format!("{}: {e}", root.label(path)));
            None
        }
    }
}
fn entry_error(e: &ignore::DirEntry, warnings: &mut Warnings) {
    if let Some(err) = e.error() {
        warnings.add(err.to_string().chars().take(300).collect());
    }
}

pub fn find(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let (page, warnings) = find_page(root, args, cancel, Output::Text)?;
    page.finish(&warnings)
}
pub fn snapshot_source(
    root: &Root,
    name: &str,
    args: &Value,
    cancel: &AtomicBool,
) -> Result<(String, Option<Value>), String> {
    let (page, warnings) = match name {
        "find" => find_page(root, args, cancel, Output::Snapshot)?,
        "grep" => grep_page(root, args, cancel, Output::Snapshot)?,
        _ => return Err("snapshot supports only find and grep".into()),
    };
    if warnings.count > 0 {
        return Err(warnings.incomplete());
    }
    let mut source = serde_json::json!({});
    if page.more {
        source["next_offset"] = page.offset.saturating_add(page.rows.len()).into();
    }
    if warnings.skipped_binary > 0 {
        source["skipped_binary"] = warnings.skipped_binary.into();
    }
    if page.omitted > 0 {
        source["omitted_rows"] = page.omitted.into();
    }
    if page.truncated > 0 {
        source["truncated_rows"] = page.truncated.into();
        source["truncation_hint"] =
            "Search for a shorter literal or read the file directly.".into();
    }
    let source = (!source.as_object().unwrap().is_empty()).then_some(source);
    Ok((page.finish(&warnings)?, source))
}

#[cfg(test)]
fn snapshot(root: &Root, name: &str, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    snapshot_source(root, name, args, cancel).map(|(text, _)| text)
}
pub fn find_hits(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Hits, String> {
    let (page, warnings) = find_page(root, args, cancel, Output::Hits)?;
    page.finish_hits(&warnings)
}
pub fn find_stat(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
) -> Result<(Hits, Vec<(PathBuf, Metadata)>), String> {
    let (mut page, warnings) = find_page(root, args, cancel, Output::Stat)?;
    let metadata = page.metadata.take().expect("stat metadata");
    let hits = page.finish_hits(&warnings)?;
    if hits.items.len() != metadata.len() {
        return Err("search metadata count mismatch".into());
    }
    Ok((hits, metadata))
}
fn find_page(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    output: Output,
) -> Result<(Page, Warnings), String> {
    if args.get("pattern").is_some_and(Value::is_null) {
        return Err("find pattern must be a string when supplied".into());
    }
    if find_engine::advanced(args) {
        return find_engine::flat_page(root, args, cancel, output);
    }
    let a = Find::deserialize(args).map_err(|_| "invalid find arguments")?;
    validate_page(a.limit)?;
    let (base, dir) = target(root, &a.path)?;
    if !dir {
        return Err("find path must be a directory".into());
    }
    let mut page = Page::for_output(a.offset, a.limit, output);
    codec::check(cancel)?;
    let matcher = a.pattern.as_deref().map(Matcher::new).transpose()?;
    let warnings = find_engine::scan(
        find_engine::Scan {
            root,
            base: &base,
            recursive: matcher.is_some(),
            hidden: a.hidden.into(),
            no_ignore: a.no_ignore,
            depth: if matcher.is_none() { Some(1) } else { None },
            exclusions: None,
            cancel,
        },
        |p, dir, _| {
            matcher
                .as_ref()
                .is_none_or(|m| !dir && m.matches(p, &base))
                .then_some(())
        },
        |p, metadata, ()| Ok(page.found_path(p, &root.label(p), metadata.clone())),
    )?;
    Ok((page, warnings))
}

// Read one line without allowing an unbounded allocation for a malformed file.
fn line_bytes<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    buf.clear();
    loop {
        codec::check(cancel)?;
        let available = reader.fill_buf().map_err(|_| "read failed".to_string())?;
        if available.is_empty() {
            return Ok(!buf.is_empty());
        }
        let newline = memchr::memchr2(b'\r', b'\n', available);
        let n = newline.unwrap_or(available.len());
        if buf.len() + n > MAX_LINE {
            return Err("line exceeds 16 MiB".into());
        }
        buf.extend_from_slice(&available[..n]);
        if let Some(i) = newline {
            let cr = available[i] == b'\r';
            reader.consume(n + 1);
            if cr
                && reader
                    .fill_buf()
                    .map_err(|_| "read failed".to_string())?
                    .first()
                    == Some(&b'\n')
            {
                reader.consume(1);
            }
            return Ok(true);
        }
        reader.consume(n);
    }
}

fn is_truncated(text: &str) -> bool {
    text.len() > EXCERPT && text.char_indices().nth(EXCERPT).is_some()
}

fn excerpt(text: &str, matched: Option<usize>) -> String {
    if !is_truncated(text) {
        return text.into();
    }
    let start = matched
        .and_then(|p| text[..p].char_indices().rev().nth(159).map(|(i, _)| i))
        .unwrap_or(0);
    let end = text[start..]
        .char_indices()
        .nth(EXCERPT)
        .map_or(text.len(), |(i, _)| start + i);
    let piece = &text[start..end];
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        piece,
        if end < text.len() { "…" } else { "" }
    )
}

fn emit(
    page: &mut Page,
    label: &str,
    n: usize,
    text: &str,
    hit: Option<usize>,
    was_truncated: bool,
) -> bool {
    // Skipped rows still count toward the offset, but have no representation
    // in this page. Avoid building excerpts, columns and JSON for them.
    if page.seen < page.offset {
        page.seen += 1;
        return true;
    }
    if page.items.is_some() {
        return match hit {
            Some(p) => page.item(serde_json::json!({"path": label, "line": n, "column": text[..p].chars().count() + 1})),
            None => page.item(serde_json::json!({"path": label, "line": n, "context": true})),
        };
    }
    use std::fmt::Write;
    let mut row = String::new();
    if page.grouped && page.last_label.as_deref() == Some(label) {
        write!(row, "  {n}").unwrap();
    } else {
        write!(row, "{label}:{n}").unwrap();
    }
    // Include a character column when the excerpt is not the whole line.
    match hit {
        Some(p) if text.len() > EXCERPT && text.char_indices().nth(EXCERPT).is_some() => {
            write!(row, ":{}:", text[..p].chars().count() + 1).unwrap();
        }
        Some(_) => row.push(':'),
        None => row.push('-'),
    }
    row.push(' ');
    row.push_str(&excerpt(text, hit));
    let before = page.rows.len();
    let omitted = page.omitted;
    let result = page.push(row, Some(label), Some(n));
    if page.rows.len() != before && page.omitted == omitted && (was_truncated || is_truncated(text))
    {
        page.truncated += 1;
    }
    result
}

fn scan<R: BufRead>(
    mut reader: R,
    re: &SearchMatcher,
    a: &Grep,
    label: &str,
    page: &mut Page,
    cancel: &AtomicBool,
    warnings: &mut Warnings,
) -> Result<bool, String> {
    let (before_context, after_context) = a.context.sides();
    let mut bytes = Vec::new();
    let mut prior: VecDeque<(usize, String, bool)> = VecDeque::new();
    let mut prior_bytes = 0usize;
    let mut number = 0usize;
    let mut last_emitted = 0usize;
    let mut after = 0usize;
    let mut count = 0usize;
    let mut invalid = false;
    let mut first = None;
    loop {
        if a.max_per_file.is_some_and(|max| count >= max) && after == 0 {
            break;
        }
        if !line_bytes(&mut reader, &mut bytes, cancel)? {
            break;
        }
        number += 1;
        let raw = if number == 1 {
            bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes)
        } else {
            &bytes
        };
        if raw.contains(&0) {
            return Err(BINARY.into());
        }
        let text = match std::str::from_utf8(raw) {
            Ok(t) => t,
            Err(_) => {
                if !invalid {
                    warnings.add(format!("{label}: invalid UTF-8; use encoding"));
                    invalid = true;
                }
                continue;
            }
        };
        let hit = re.find(text);
        if a.max_per_file.is_some_and(|max| count >= max) {
            if after > 0 {
                if !emit(page, label, number, text, None, false) {
                    return Ok(false);
                }
                after -= 1;
                continue;
            }
            break;
        }
        if let Some(start) = hit {
            count += 1;
            if page.items.is_some()
                && !matches!(a.mode.as_str(), "lines" | "grouped")
                && first.is_none()
            {
                first = Some((number, text[..start].chars().count() + 1));
            }
            if a.mode == "files" {
                return Ok(match first {
                    Some((line, column)) => page.file_hit(label, line, column),
                    None => page.path(label, false),
                });
            }
            if a.mode == "count" {
                if a.max_per_file == Some(count) {
                    break;
                }
                continue;
            }
            for (n, t, truncated) in &prior {
                if *n > last_emitted {
                    if !emit(page, label, *n, t, None, *truncated) {
                        return Ok(false);
                    }
                    last_emitted = *n;
                }
            }
            if !emit(page, label, number, text, hit, false) {
                return Ok(false);
            }
            last_emitted = number;
            after = after_context;
        } else if matches!(a.mode.as_str(), "lines" | "grouped") && after > 0 {
            if !emit(page, label, number, text, None, false) {
                return Ok(false);
            }
            last_emitted = number;
            after -= 1;
        }
        if matches!(a.mode.as_str(), "lines" | "grouped") && before_context > 0 {
            if prior.len() == before_context
                && let Some((_, old, _)) = prior.pop_front()
            {
                prior_bytes -= old.capacity() + std::mem::size_of::<(usize, String, bool)>();
            }
            // Retain only the excerpt for context. A matching line has already been emitted.
            let stored = if text.len() > EXCERPT {
                excerpt(text, hit)
            } else {
                text.to_owned()
            };
            prior_bytes = prior_bytes
                .saturating_add(stored.capacity() + std::mem::size_of::<(usize, String, bool)>());
            if prior_bytes > CONTEXT_BYTES {
                return Err("context exceeds the 16 MiB search cache; reduce context".into());
            }
            prior.push_back((number, stored, is_truncated(text)));
        }
    }
    if a.mode == "count" && count > 0 {
        return Ok(page.count(label, count, first, a.max_per_file == Some(count)));
    }
    Ok(true)
}

fn scan_file(
    file: File,
    re: &SearchMatcher,
    a: &Grep,
    label: &str,
    page: &mut Page,
    cancel: &AtomicBool,
    warnings: &mut Warnings,
) -> Result<bool, String> {
    let mut reader = BufReader::new(file);
    let prefix = reader
        .fill_buf()
        .map_err(|_| "cannot read file".to_string())?;
    let utf16 = prefix.starts_with(&[0xff, 0xfe]) || prefix.starts_with(&[0xfe, 0xff]);
    let explicit_utf8 = a
        .encoding
        .as_deref()
        .is_some_and(|e| e.eq_ignore_ascii_case("utf-8") || e.eq_ignore_ascii_case("utf8"));
    if explicit_utf8 && utf16 {
        return Err("encoding conflicts with BOM".into());
    }
    if (!explicit_utf8 && a.encoding.is_some()) || utf16 {
        let mut raw = Vec::new();
        reader
            .take((codec::MAX_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|_| "cannot read file".to_string())?;
        if raw.len() > codec::MAX_BYTES {
            return Err("encoded file exceeds 16 MiB".into());
        }
        let (text, _) = codec::decode(&raw, a.encoding.as_deref())?;
        scan(
            Cursor::new(text.as_bytes()),
            re,
            a,
            label,
            page,
            cancel,
            warnings,
        )
    } else {
        if prefix.contains(&0) {
            return Err(PREFIX_BINARY.into());
        }
        scan(reader, re, a, label, page, cancel, warnings)
    }
}

type OpenJob = (usize, PathBuf);
type OpenResult = (usize, PathBuf, Result<File, String>);
type OpenedFile = (PathBuf, Result<File, String>);
struct OpenPool {
    jobs: std::sync::mpsc::SyncSender<OpenJob>,
    results: std::sync::mpsc::Receiver<OpenResult>,
}
impl OpenPool {
    fn open(&self, paths: Vec<PathBuf>, cancel: &AtomicBool) -> Result<Vec<OpenedFile>, String> {
        let n = paths.len();
        for (i, path) in paths.into_iter().enumerate() {
            codec::check(cancel)?;
            self.jobs
                .send((i, path))
                .map_err(|_| "search worker failed")?;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.results.recv().map_err(|_| "search worker failed")?);
        }
        codec::check(cancel)?;
        out.sort_unstable_by_key(|item| item.0);
        Ok(out.into_iter().map(|(_, p, f)| (p, f)).collect())
    }
}

pub fn grep(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let (page, warnings) = grep_page(root, args, cancel, Output::Text)?;
    page.finish(&warnings)
}
pub fn grep_hits(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Hits, String> {
    let (page, warnings) = grep_page(root, args, cancel, Output::Hits)?;
    page.finish_hits(&warnings)
}
fn grep_page(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    output: Output,
) -> Result<(Page, Warnings), String> {
    let shared_error = std::cell::Cell::new(false);
    let result = grep_page_with_walk(root, args, cancel, output, Some(&shared_error));
    if shared_error.get() {
        codec::check(cancel)?;
        // Parent errors can precede the next root and the shared ignore cache
        // can suppress subsequent reports. Recheck with independent walkers
        // to preserve error timing, pagination, and early termination.
        grep_page_with_walk(root, args, cancel, output, None)
    } else {
        result
    }
}
type WalkEntries<'a> = Box<dyn Iterator<Item = Result<ignore::DirEntry, ignore::Error>> + 'a>;
fn grep_page_with_walk(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    output: Output,
    shared_error: Option<&std::cell::Cell<bool>>,
) -> Result<(Page, Warnings), String> {
    if [
        "glob",
        "encoding",
        "path",
        "paths",
        "max_per_file",
        "literal",
    ]
    .iter()
    .any(|key| args.get(*key).is_some_and(Value::is_null))
    {
        return Err("grep optional arguments cannot be null".into());
    }
    let a = Grep::deserialize(args).map_err(|_| "invalid grep arguments")?;
    if a.path.is_some() && a.paths.is_some() {
        return Err("path and paths are mutually exclusive".into());
    }
    if a.paths.as_ref().is_some_and(Vec::is_empty) {
        return Err("paths must be nonempty".into());
    }
    if a.max_per_file == Some(0) {
        return Err("max_per_file must be positive".into());
    }
    validate_page(a.limit)?;
    if !matches!(a.mode.as_str(), "grouped" | "lines" | "files" | "count") {
        return Err("invalid mode".into());
    }
    if a.context.sides() != (0, 0) && !matches!(a.mode.as_str(), "grouped" | "lines") {
        return Err("context requires grouped or lines mode".into());
    }
    if let Some(enc) = &a.encoding
        && !matches!(
            enc.to_ascii_lowercase().as_str(),
            "utf-8" | "utf8" | "gbk" | "gb18030" | "utf-16le" | "utf-16be"
        )
    {
        return Err("unsupported encoding".into());
    }
    let re = SearchMatcher::new(&a)?;
    let matcher = a.glob.as_deref().map(Matcher::new).transpose()?;
    let mut page = Page::for_output(a.offset, a.limit, output);
    page.grouped = a.mode == "grouped" && page.items.is_none();
    let mut warnings = Warnings::default();
    codec::check(cancel)?;
    let single = if a.paths.is_none() {
        Some(target(root, a.path.as_deref().unwrap_or("."))?)
    } else {
        None
    };
    let mut multiple = Vec::new();
    if let Some(paths) = &a.paths {
        for selected in paths {
            codec::check(cancel)?;
            match target(root, selected) {
                Ok(target) => multiple.push(target),
                Err(e) => warnings.add(format!("{selected}: {e}")),
            }
        }
    }
    if multiple.len() > 1 {
        let mut unique = HashSet::new();
        multiple.retain(|(path, _)| unique.insert(scope_key(path)));
    }
    let scopes = if multiple.len() > 1 {
        overlapping_scopes(&multiple, cancel)?
    } else {
        Scopes::default()
    };
    // A shared walker reuses parent and global ignore matchers. Intersecting
    // scopes and explicit files retain the individual traversal semantics.
    let mut shared_walk = if shared_error.is_some()
        && multiple.len() > 1
        && multiple.iter().all(|(_, dir)| *dir)
        && scopes.overlaps.iter().all(|overlap| !overlap)
    {
        let roots = multiple.iter().map(|(path, _)| path.clone()).collect();
        let (entries, errors) = walk_roots(roots, a.hidden.into(), a.no_ignore, true, None, None);
        let entries = entries.inspect(|entry| {
            if match entry {
                Ok(e) => e.error().is_some(),
                Err(_) => true,
            } {
                shared_error.unwrap().set(true);
            }
        });
        Some((entries.peekable(), errors))
    } else {
        None
    };
    let using_shared_walk = shared_walk.is_some();
    let mut visited = HashSet::new();
    for (index, (base, dir)) in single.into_iter().chain(multiple).enumerate() {
        codec::check(cancel)?;
        if !dir {
            let label = root.label(&base);
            if matcher
                .as_ref()
                .is_none_or(|m| m.matches(&base, base.parent().unwrap_or(&base)))
                && first_in_overlap(&base, index, &scopes, &mut visited)
            {
                let scope = base.parent().ok_or("file has no parent")?;
                match root.open_read(&base, scope).and_then(|file| {
                    scan_file(file, &re, &a, &label, &mut page, cancel, &mut warnings)
                }) {
                    Ok(_) => (),
                    Err(e) => {
                        codec::check(cancel)?;
                        let e = if e == PREFIX_BINARY { BINARY } else { &e };
                        warnings.add(format!("{label}: {e}"));
                    }
                }
            }
        } else {
            let (mut entries, walk_errors): (WalkEntries<'_>, _) = if let Some((entries, errors)) =
                shared_walk.as_mut()
            {
                let current_base = &base;
                let current = std::iter::from_fn(move || {
                    if entries.peek().is_some_and(|e| {
                        e.as_ref()
                            .is_ok_and(|e| !e.path().starts_with(current_base))
                    }) {
                        None
                    } else {
                        entries.next()
                    }
                });
                (Box::new(current), Arc::clone(errors))
            } else {
                let (entries, errors) = walk(&base, a.hidden.into(), a.no_ignore, true, None, None);
                (Box::new(entries), errors)
            };
            std::thread::scope(|threads| -> Result<(), String> {
                let mut pool: Option<OpenPool> = None;
                let mut batch_size: usize = 1;
                let mut exhausted = false;
                'search: loop {
                    let mut paths = Vec::with_capacity(batch_size);
                    while paths.len() < batch_size {
                        codec::check(cancel)?;
                        let entry = entries.next();
                        if shared_error.is_some_and(std::cell::Cell::get) {
                            return Err("shared walk requires independent traversal".into());
                        }
                        let Some(entry) = entry else {
                            exhausted = true;
                            break;
                        };
                        let e = match entry {
                            Ok(e) => e,
                            Err(e) => {
                                warnings.add(e.to_string().chars().take(300).collect());
                                continue;
                            }
                        };
                        entry_error(&e, &mut warnings);
                        let path = e.path();
                        if !e.file_type().is_some_and(|t| t.is_file())
                            || !same_scope(root, &base, path)
                            || matcher.as_ref().is_some_and(|m| !m.matches(path, &base))
                            || !first_in_overlap(path, index, &scopes, &mut visited)
                        {
                            continue;
                        }
                        paths.push(path.to_path_buf());
                    }
                    if paths.len() >= 16 && pool.is_none() {
                        let (jobs, rx) = std::sync::mpsc::sync_channel::<OpenJob>(128);
                        let rx = Arc::new(Mutex::new(rx));
                        let (tx, results) = std::sync::mpsc::sync_channel::<OpenResult>(128);
                        for _ in 0..4 {
                            let rx = Arc::clone(&rx);
                            let tx = tx.clone();
                            let base = &base;
                            threads.spawn(move || {
                                loop {
                                    let job = { rx.lock().unwrap().recv() };
                                    let Ok((index, path)) = job else {
                                        break;
                                    };
                                    let file = codec::check(cancel)
                                        .and_then(|_| root.open_read(&path, base));
                                    if tx.send((index, path, file)).is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                        drop(tx);
                        pool = Some(OpenPool { jobs, results });
                    }
                    let opened = if let Some(pool) = &pool {
                        pool.open(paths, cancel)?
                    } else {
                        let mut opened = Vec::with_capacity(paths.len());
                        for path in paths {
                            codec::check(cancel)?;
                            let file = root.open_read(&path, &base);
                            opened.push((path, file));
                        }
                        opened
                    };
                    let seen_before = page.seen;
                    for (path, file) in opened {
                        codec::check(cancel)?;
                        let label = root.label(&path);
                        let file = match file {
                            Ok(file) => file,
                            Err(e) if e == "links and non-files forbidden" => continue,
                            Err(e) => {
                                warnings.add(format!("{label}: {e}"));
                                continue;
                            }
                        };
                        match scan_file(file, &re, &a, &label, &mut page, cancel, &mut warnings) {
                            Ok(true) => (),
                            Ok(false) => break 'search,
                            Err(e) if e == PREFIX_BINARY => warnings.skipped_binary += 1,
                            Err(e) => {
                                codec::check(cancel)?;
                                warnings.add(format!("{label}: {e}"));
                            }
                        }
                    }
                    if exhausted {
                        break;
                    }
                    // Grow while searching sparse files. Once matches appear,
                    // bound lookahead by the number of rows needed for this page.
                    batch_size = batch_size.saturating_mul(4).clamp(8, 128);
                    if page.seen != seen_before {
                        let remaining = page
                            .offset
                            .saturating_add(page.limit)
                            .saturating_sub(page.seen)
                            .saturating_add(1);
                        batch_size = batch_size.min(remaining);
                    }
                }
                Ok(())
            })?;
            let walk_warnings = std::mem::take(&mut *walk_errors.lock().unwrap());
            if using_shared_walk
                && walk_warnings.count != 0
                && let Some(shared_error) = shared_error
            {
                shared_error.set(true);
                return Err("shared walk requires independent traversal".into());
            }
            warnings.merge(&walk_warnings);
        }
        if page.more {
            break;
        }
    }
    Ok((page, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::Ordering;
    use tempfile::tempdir;

    #[test]
    fn shared_walk_matches_individual_roots() {
        let d = tempdir().unwrap();
        for dir in ["a", "b", "a/sub", "b/sub", "a/.git"] {
            fs::create_dir_all(d.path().join(dir)).unwrap();
        }
        fs::write(d.path().join(".ignore"), "root-skip.txt\n").unwrap();
        fs::write(d.path().join("a/.ignore"), "skip.txt\n").unwrap();
        fs::write(d.path().join("b/.ignore"), "other.txt\n").unwrap();
        for file in [
            "a/skip.txt",
            "a/other.txt",
            "a/root-skip.txt",
            "a/sub/x.txt",
            "b/skip.txt",
            "b/other.txt",
            "b/sub/x.txt",
            "a/.git/inside.txt",
        ] {
            fs::write(d.path().join(file), "hit\nhit\n").unwrap();
        }
        let root = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        for options in [
            json!({}),
            json!({"glob":"sub/*.txt"}),
            json!({"no_ignore":true}),
            json!({"hidden":true, "max_per_file":1}),
        ] {
            let mut expected = Vec::new();
            for path in ["b", "a"] {
                let mut args = options.clone();
                args["path"] = json!(path);
                args["pattern"] = json!("hit");
                args["limit"] = json!(100);
                expected.extend(grep_hits(&root, &args, &cancel).unwrap().items);
            }
            let mut args = options.clone();
            args["paths"] = json!(["b", "a"]);
            args["pattern"] = json!("hit");
            args["limit"] = json!(100);
            assert_eq!(grep_hits(&root, &args, &cancel).unwrap().items, expected);
            if expected.len() > 2 {
                args["offset"] = json!(1);
                args["limit"] = json!(2);
                let page = grep_hits(&root, &args, &cancel).unwrap();
                assert_eq!(page.items, expected[1..3]);
                assert_eq!(page.next, (expected.len() > 3).then_some(3));
            }
        }
        let args =
            json!({"paths":["a/.git", "b/sub", "b", "a", "a"], "pattern":"hit", "limit":100});
        let hits = grep_hits(&root, &args, &cancel).unwrap();
        assert!(
            hits.items
                .iter()
                .any(|item| item["path"] == "a/.git/inside.txt")
        );
    }

    #[test]
    fn grep_multiple_roots_limits_and_paging() {
        let d = tempdir().unwrap();
        fs::create_dir_all(d.path().join("sub")).unwrap();
        fs::write(d.path().join("sub/a.py"), "hit\nhit\nhit\n").unwrap();
        fs::write(d.path().join("b.mjs"), "hit\nhit\nhit\n").unwrap();
        fs::write(d.path().join("other.txt"), "hit\n").unwrap();
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        let args = json!({"paths":["sub", ".", "sub/a.py"], "pattern":"hit",
            "glob":"{*.mjs,*.py}", "max_per_file":2, "mode":"lines"});
        let all = grep_hits(&r, &args, &c).unwrap().items;
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], json!({"path":"sub/a.py","line":1,"column":1}));
        assert_eq!(all[2], json!({"path":"b.mjs","line":1,"column":1}));
        let mut page = args.clone();
        page["limit"] = 2.into();
        let first = grep_hits(&r, &page, &c).unwrap();
        assert_eq!(first.next, Some(2));
        page["offset"] = 2.into();
        let second = grep_hits(&r, &page, &c).unwrap();
        assert_eq!(second.items, all[2..]);
        assert_eq!(second.next, None);
        for mode in ["count", "files"] {
            let mut q = args.clone();
            q["mode"] = mode.into();
            let items = grep_hits(&r, &q, &c).unwrap().items;
            assert_eq!(items.len(), 2);
            if mode == "count" {
                assert!(items.iter().all(|i| i["count"] == 2));
            }
        }
        assert!(grep_hits(&r, &json!({"path":".","paths":["."],"pattern":"hit"}), &c).is_err());
        assert!(grep_hits(&r, &json!({"paths":[],"pattern":"hit"}), &c).is_err());
        assert!(grep_hits(&r, &json!({"pattern":"hit","max_per_file":0}), &c).is_err());
        assert!(grep_hits(&r, &json!({"paths":["sub","missing"],"pattern":"hit"}), &c).is_err());
        assert!(
            grep_hits(
                &r,
                &json!({"paths":["missing","also-missing"],"pattern":"hit"}),
                &c
            )
            .is_err()
        );
    }

    #[test]
    fn grep_file_limit_keeps_context_and_stops_reading() {
        let d = tempdir().unwrap();
        let mut data = b"before\nhit\nafter\n".to_vec();
        data.extend_from_slice(&vec![b'x'; 20_000]);
        data.push(0);
        fs::write(d.path().join("a.txt"), data).unwrap();
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        let q = json!({"path":"a.txt","pattern":"hit","max_per_file":1,"context":1});
        let items = grep_hits(&r, &q, &c).unwrap().items;
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["context"], true);
        assert_eq!(items[1]["column"], 1);
        assert_eq!(items[2]["context"], true);
    }

    #[test]
    fn grep_count_marks_only_reached_limits() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("a.txt"), "hit\nhit\nhit\n").unwrap();
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        let q = json!({"path":"a.txt","pattern":"hit","mode":"count","max_per_file":2});
        let hit = grep_hits(&r, &q, &c).unwrap().items.remove(0);
        assert_eq!(
            hit,
            json!({"path":"a.txt","count":2,"line":1,"column":1,"at_limit":true})
        );
        assert!(grep(&r, &q, &c).unwrap().contains("a.txt: >=2"));
        assert!(snapshot(&r, "grep", &q, &c).unwrap().contains("a.txt: >=2"));
        let q = json!({"path":"a.txt","pattern":"hit","mode":"count","max_per_file":4});
        let hit = grep_hits(&r, &q, &c).unwrap().items.remove(0);
        assert_eq!(hit, json!({"path":"a.txt","count":3,"line":1,"column":1}));
        assert!(grep(&r, &q, &c).unwrap().contains("a.txt: 3"));
    }

    #[test]
    fn grep_explicit_file_and_walk_overlap_respect_root_filters() {
        let d = tempdir().unwrap();
        fs::create_dir_all(d.path().join("sub")).unwrap();
        fs::write(d.path().join("sub/a.py"), "hit\n").unwrap();
        fs::write(d.path().join("sub/ignored.py"), "hit\n").unwrap();
        fs::write(d.path().join(".gitignore"), "ignored.py\n").unwrap();
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        for paths in [json!(["sub/a.py", "."]), json!([".", "sub/a.py"])] {
            let hits = grep_hits(&r, &json!({"paths":paths,"pattern":"hit"}), &c).unwrap();
            assert_eq!(hits.items.len(), 1);
            assert_eq!(hits.items[0]["path"], "sub/a.py");
        }
        let hits = grep_hits(
            &r,
            &json!({"paths":["sub", "."],"glob":"sub/*.py","pattern":"hit"}),
            &c,
        )
        .unwrap();
        assert_eq!(hits.items.len(), 1);
        let hits = grep_hits(
            &r,
            &json!({"paths":[".","sub/ignored.py"],"pattern":"hit"}),
            &c,
        )
        .unwrap();
        assert_eq!(hits.items.len(), 2);
    }

    #[test]
    fn grep_duplicate_roots_do_not_hide_ancestor_overlap() {
        let d = tempdir().unwrap();
        fs::create_dir_all(d.path().join("tree/sub")).unwrap();
        fs::write(d.path().join("tree/sub/a.txt"), "hit\nhit\nhit\n").unwrap();
        fs::write(d.path().join("tree/b.txt"), "hit\nhit\n").unwrap();
        fs::write(d.path().join("tree/sub/ignored.txt"), "hit\n").unwrap();
        fs::write(d.path().join(".gitignore"), "ignored.txt\n").unwrap();
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        for paths in [
            json!(["tree", "tree/sub", "tree/sub"]),
            json!(["tree/sub", "tree/sub", "tree"]),
            json!(["tree/sub/a.txt", "tree/sub/a.txt", "tree"]),
            json!(["tree", "tree/sub/a.txt", "tree/sub/a.txt"]),
        ] {
            for mode in ["lines", "count"] {
                let hits = grep_hits(
                    &r,
                    &json!({"paths":paths,"pattern":"hit",
                    "mode":mode,"max_per_file":1}),
                    &c,
                )
                .unwrap()
                .items;
                assert_eq!(hits.len(), 2, "{paths} {mode}: {hits:?}");
                assert_ne!(hits[0]["path"], hits[1]["path"]);
                if mode == "count" {
                    assert!(
                        hits.iter()
                            .all(|h| h["count"] == 1 && h["at_limit"] == true)
                    );
                }
            }
        }
        let hits = grep_hits(
            &r,
            &json!({"paths":["tree/sub","tree/sub","tree"],
            "pattern":"hit","glob":"sub/*.txt","max_per_file":1}),
            &c,
        )
        .unwrap()
        .items;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "tree/sub/a.txt");
        let hits = grep_hits(
            &r,
            &json!({"paths":["tree","tree/sub/ignored.txt",
            "tree/sub/ignored.txt"],"pattern":"hit","max_per_file":1}),
            &c,
        )
        .unwrap()
        .items;
        assert_eq!(hits.len(), 3);
    }

    #[test]
    fn grep_large_roots_preserve_order_and_page_boundaries() {
        let d = tempdir().unwrap();
        for folder in ["a", "b"] {
            fs::create_dir(d.path().join(folder)).unwrap();
            for i in 0..40 {
                fs::write(d.path().join(folder).join(format!("{i:02}.txt")), "hit\n").unwrap();
            }
        }
        let r = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let c = AtomicBool::new(false);
        let q = json!({"paths":["b","a"],"pattern":"hit","mode":"lines","limit":80});
        let all = grep_hits(&r, &q, &c).unwrap().items;
        assert_eq!(all.len(), 80);
        assert_eq!(all[0]["path"], "b/00.txt");
        assert_eq!(all[40]["path"], "a/00.txt");
        let mut page = q;
        page["offset"] = 35.into();
        page["limit"] = 10.into();
        assert_eq!(grep_hits(&r, &page, &c).unwrap().items, all[35..45]);
    }

    #[test]
    fn snapshot_reports_only_returned_truncated_rows() {
        let dir = tempdir().unwrap();
        let literal = "字".repeat(1387);
        fs::write(
            dir.path().join("long.txt"),
            format!("{literal}\nshort\nneedle\n"),
        )
        .unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let (text, source) = snapshot_source(
            &root,
            "grep",
            &json!({"path":"long.txt","pattern":literal,"literal":true}),
            &cancel,
        )
        .unwrap();
        assert!(!text.contains(&literal));
        let source = source.unwrap();
        assert_eq!(source["truncated_rows"], 1);
        assert!(source["truncation_hint"].as_str().unwrap().contains("read"));
        let (_, source) = snapshot_source(
            &root,
            "grep",
            &json!({"path":"long.txt","pattern":"needle","context":2,"limit":1}),
            &cancel,
        )
        .unwrap();
        assert_eq!(source.unwrap()["truncated_rows"], 1);
        let (_, source) = snapshot_source(
            &root,
            "grep",
            &json!({"path":"long.txt","pattern":"needle","context":2,"offset":1,"limit":1}),
            &cancel,
        )
        .unwrap();
        assert!(
            source
                .as_ref()
                .is_none_or(|s| s.get("truncated_rows").is_none())
        );
    }

    #[test]
    fn mixed_encoding_errors_report_both_counts_without_results() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"needle\n").unwrap();
        fs::write(dir.path().join("b.bin"), b"a\0b\0").unwrap();
        fs::write(dir.path().join("c.txt"), b"\xff\n").unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let args = json!({"pattern":"needle"});
        for error in [
            grep_hits(&root, &args, &cancel).err().unwrap(),
            snapshot_source(&root, "grep", &args, &cancel).unwrap_err(),
        ] {
            assert!(
                error.contains("incomplete: 1")
                    && error.contains("skipped 1 files with NUL")
                    && error.contains("encoding")
            );
            assert!(!error.contains("a.txt:1"));
            assert!(error.len() <= WARNING_BYTES);
        }
    }

    #[test]
    fn explicit_null_search_options_are_rejected() {
        let (_dir, root) = setup();
        let cancel = AtomicBool::new(false);
        assert!(find(&root, &json!({"pattern":null}), &cancel).is_err());
        for key in ["glob", "encoding"] {
            let mut args = json!({"pattern":"needle"});
            args[key] = Value::Null;
            assert!(grep(&root, &args, &cancel).is_err());
        }
    }

    #[test]
    fn grep_reports_skipped_nul_and_late_nul_as_incomplete() {
        let d = tempdir().unwrap();
        fs::write(d.path().join("a.txt"), b"needle\n").unwrap();
        fs::write(d.path().join("b.bin"), [b'n', 0, b'e', 0]).unwrap();
        let root = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let args = json!({"pattern":"needle"});
        let text = grep(&root, &args, &cancel).unwrap();
        assert!(text.contains("a.txt") && text.contains("skipped 1 files with NUL"));
        let hits = grep_hits(&root, &args, &cancel).unwrap();
        assert_eq!(hits.skipped_binary, 1);
        assert_eq!(hits.items.len(), 1);
        assert!(
            snapshot(&root, "grep", &args, &cancel)
                .unwrap()
                .contains("skipped 1 files with NUL")
        );
        assert!(grep(&root, &json!({"path":"b.bin","pattern":"needle"}), &cancel).is_err());
        let mut late = b"needle\n".to_vec();
        late.extend_from_slice(&vec![b'x'; 20_000]);
        late.push(0);
        fs::write(d.path().join("c.txt"), late).unwrap();
        for mode in ["lines", "count"] {
            let err = grep(&root, &json!({"pattern":"needle","mode":mode}), &cancel).unwrap_err();
            assert!(err.contains("incomplete") && err.contains("c.txt") && err.contains("NUL"));
            assert!(grep_hits(&root, &json!({"pattern":"needle","mode":mode}), &cancel).is_err());
        }
    }

    #[test]
    fn literal_newlines_are_rejected_without_changing_regex_mode() {
        let (_dir, root) = setup();
        let cancel = AtomicBool::new(false);
        for pattern in ["a\nb", "a\rb"] {
            assert!(
                grep(&root, &json!({"pattern":pattern,"literal":true}), &cancel)
                    .unwrap_err()
                    .contains("within one line")
            );
            assert!(grep(&root, &json!({"pattern":pattern}), &cancel).is_ok());
        }
    }

    #[test]
    fn stat_retains_only_emitted_paths_and_metadata() {
        let (dir, _) = setup();
        let valid = dir.path().join("-dash.txt");
        let missing = dir.path().join("missing.txt");
        let metadata = fs::metadata(&valid).unwrap();
        let mut page = Page::for_output(1, 1, Output::Stat);
        assert!(page.found_path(&missing, "skipped", metadata.clone()));
        assert!(page.found_path(&valid, "valid", metadata.clone()));
        assert!(!page.found_path(&missing, "probe", metadata));
        let entries = page.metadata.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, valid);
    }

    fn setup() -> (tempfile::TempDir, Root) {
        let d = tempdir().unwrap();
        for (name, text) in [
            ("中文 空格.txt", "first\nNeedle\nlast\nNeedle again\n"),
            ("-dash.txt", "needle [x]\n"),
            (".hidden.txt", "Needle\n"),
            (".git/config", "Needle\n"),
            ("sub/.git/config", "Needle\n"),
            ("sub/ignored.txt", "Needle\n"),
            (".gitignore", "ignored.txt\n"),
            ("sub/ok.py", "Needle\n"),
            ("sub/deep/x.py", "Needle\n"),
        ] {
            let p = d.path().join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        let root = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        (d, root)
    }
    #[test]
    fn structured_search_uses_native_locations() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        let listing = find_hits(&r, &json!({}), &c).unwrap();
        assert!(listing.items.contains(&json!({"path":"sub","dir":true})));
        let files = find_hits(&r, &json!({"pattern":"*.py"}), &c).unwrap();
        assert_eq!(
            files.items,
            vec![json!({"path":"sub/deep/x.py"}), json!({"path":"sub/ok.py"})]
        );
        fs::write(
            d.path().join("odd.txt"),
            "a:/b:3: text\n字:/: Needle\nend:/\n",
        )
        .unwrap();
        let lines = grep_hits(
            &r,
            &json!({"path":"odd.txt","pattern":"Needle","context":1}),
            &c,
        )
        .unwrap();
        assert_eq!(
            lines.items,
            vec![
                json!({"path":"odd.txt","line":1,"context":true}),
                json!({"path":"odd.txt","line":2,"column":6}),
                json!({"path":"odd.txt","line":3,"context":true}),
            ]
        );
        assert_eq!(
            grep_hits(
                &r,
                &json!({"path":"odd.txt","pattern":"Needle","mode":"count"}),
                &c
            )
            .unwrap()
            .items,
            vec![json!({"path":"odd.txt","count":1,"line":2,"column":6})]
        );
        assert_eq!(
            grep_hits(
                &r,
                &json!({"path":"odd.txt","pattern":"Needle","mode":"files"}),
                &c
            )
            .unwrap()
            .items,
            vec![json!({"path":"odd.txt","line":2,"column":6})]
        );
        let empty = grep_hits(&r, &json!({"pattern":"nothing-matches-here"}), &c).unwrap();
        assert!(empty.items.is_empty() && empty.next.is_none());
        fs::write(d.path().join("bad.txt"), [0xff, b'\n']).unwrap();
        assert!(grep_hits(&r, &json!({"path":"bad.txt","pattern":"x"}), &c).is_err());
        fs::write(
            d.path().join("bad.txt"),
            [0xff, b'\n', b'x', b'\n', b'x', b'\n'],
        )
        .unwrap();
        for mode in ["lines", "files", "count"] {
            let error = grep_hits(
                &r,
                &json!({"path":"bad.txt","pattern":"x","limit":1,"mode":mode}),
                &c,
            )
            .err()
            .unwrap();
            assert!(error.contains("invalid UTF-8"));
            assert!(
                grep(
                    &r,
                    &json!({"path":"bad.txt","pattern":"x","limit":1,"mode":mode}),
                    &c
                )
                .unwrap_err()
                .contains("invalid UTF-8")
            );
        }
    }
    #[test]
    fn structured_pages_preserve_offsets_and_reject_oversized_paths() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::write(d.path().join("many.txt"), "X\n".repeat(3000)).unwrap();
        let mut offset = 0;
        let mut lines = Vec::new();
        loop {
            let p = grep_hits(
                &r,
                &json!({"path":"many.txt","pattern":"X","offset":offset,"limit":usize::MAX}),
                &c,
            )
            .unwrap();
            assert!(
                serde_json::to_vec(&json!({"items":p.items,"next":p.next}))
                    .unwrap()
                    .len()
                    <= 11_400
            );
            lines.extend(p.items.iter().map(|v| v["line"].as_u64().unwrap()));
            match p.next {
                Some(n) => {
                    assert!(n > offset);
                    offset = n;
                }
                None => break,
            }
        }
        assert_eq!(lines, (1..=3000).collect::<Vec<_>>());
        let mut page = Page::hits(0, 10);
        assert!(!page.path(&"字".repeat(5000), false));
        assert!(page.finish_hits(&Warnings::default()).is_err());
    }
    #[test]
    fn context_pages_count_skipped_rows_before_rendering() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::write(d.path().join("context.txt"), "前\nneedle\n间\nneedle\n后\n").unwrap();
        let all = grep_hits(
            &r,
            &json!({"path":"context.txt","pattern":"needle","context":1}),
            &c,
        )
        .unwrap();
        let page = grep_hits(
            &r,
            &json!({"path":"context.txt","pattern":"needle","context":1,"offset":2,"limit":2}),
            &c,
        )
        .unwrap();
        assert_eq!(page.items, all.items[2..4]);
        assert_eq!(page.next, Some(4));
        let text = grep(
            &r,
            &json!({"path":"context.txt","pattern":"needle","context":1,"offset":2,"limit":2}),
            &c,
        )
        .unwrap();
        assert!(text.starts_with("context.txt:3-"));
        assert!(text.contains("[next offset=4]"));
    }
    #[test]
    fn stat_find_matches_direct_metadata_for_alias_and_pages() {
        let d = tempdir().unwrap();
        let project = d.path().join("project");
        let outside = d.path().join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(outside.join("dir")).unwrap();
        fs::write(outside.join("one.txt"), "hello").unwrap();
        let mut aliases = BTreeMap::new();
        aliases.insert("ext".into(), outside);
        let root = Root::new(&project, false, aliases).unwrap();
        let cancel = AtomicBool::new(false);
        let mut offset = 0;
        let mut count = 0;
        loop {
            let (hits, metadata) = find_stat(
                &root,
                &json!({"path":"@ext","offset":offset,"limit":1}),
                &cancel,
            )
            .unwrap();
            assert_eq!(hits.items.len(), metadata.len());
            for (hit, (real, m)) in hits.items.iter().zip(metadata.iter()) {
                let path = hit["path"].as_str().unwrap();
                assert_eq!(&root.resolve(path, Kind::Entry).unwrap(), real);
                assert_eq!(
                    crate::stat::info(path, m).unwrap(),
                    crate::stat::item(&root, path, &cancel).unwrap()
                );
                count += 1;
            }
            match hits.next {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(count, 2);
    }
    #[cfg(unix)]
    #[test]
    fn stat_walk_rejects_replaced_ancestor() {
        let d = tempdir().unwrap();
        let base = d.path().join("base");
        let outside = d.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("file.txt"), "outside").unwrap();
        let root = Root::new(&base, false, BTreeMap::new()).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("redirect")).unwrap();
        assert!(crate::fsroot::canonical_without_links(&base.join("redirect/file.txt")).is_err());
    }
    #[test]
    fn snapshots_are_bounded_and_discard_partial_results_on_error() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::write(
            d.path().join("snapshot.txt"),
            format!("{}\n", "X".repeat(120)).repeat(5000),
        )
        .unwrap();
        let args = json!({"path":"snapshot.txt","pattern":"X","limit":usize::MAX});
        let normal = grep(&r, &args, &c).unwrap();
        let large = snapshot(&r, "grep", &args, &c).unwrap();
        assert!(normal.len() <= codec::REPLY_BYTES);
        assert!(large.len() > codec::REPLY_BYTES && large.len() <= 256 * 1024);
        let next: usize = large
            .lines()
            .last()
            .unwrap()
            .strip_prefix("[next offset=")
            .unwrap()
            .strip_suffix(']')
            .unwrap()
            .parse()
            .unwrap();
        let page = snapshot(
            &r,
            "grep",
            &json!({"path":"snapshot.txt","pattern":"X","offset":next,"limit":1}),
            &c,
        )
        .unwrap();
        assert!(page.starts_with(&format!("snapshot.txt:{}:", next + 1)));
        assert_eq!(
            snapshot(&r, "find", &json!({"limit":1}), &c).unwrap(),
            find(&r, &json!({"limit":1}), &c).unwrap()
        );
        fs::write(d.path().join("bad.txt"), b"secret X\n\xff\n").unwrap();
        let error = snapshot(&r, "grep", &json!({"path":"bad.txt","pattern":"X"}), &c).unwrap_err();
        assert!(error.contains("invalid UTF-8") && !error.contains("secret X"));
        assert!(snapshot(&r, "other", &args, &c).is_err());
    }
    #[test]
    fn search_contract() {
        let (_d, r) = setup();
        let c = AtomicBool::new(false);
        let f = find(&r, &json!({"pattern":"*.txt","hidden":true}), &c).unwrap();
        let g = grep(
            &r,
            &json!({"pattern":"Needle","glob":"*.txt","hidden":true}),
            &c,
        )
        .unwrap();
        assert!(f.contains("中文 空格.txt") && f.contains(".hidden.txt"));
        assert!(!f.contains("ignored.txt") && !g.contains("ignored.txt"));
        assert!(!g.contains(".git/"));
        assert!(
            !find(&r, &json!({"pattern":"*.txt"}), &c)
                .unwrap()
                .contains(".hidden.txt")
        );
        let lines = grep(
            &r,
            &json!({"path":"中文 空格.txt","pattern":"Needle","context":1,"mode":"lines"}),
            &c,
        )
        .unwrap();
        assert!(lines.contains("中文 空格.txt:1- first"));
        assert!(lines.contains("中文 空格.txt:2: Needle"));
        assert_eq!(
            grep(
                &r,
                &json!({"path":"中文 空格.txt","pattern":"Needle","mode":"count"}),
                &c
            )
            .unwrap(),
            "中文 空格.txt: 2"
        );
        assert_eq!(
            grep(
                &r,
                &json!({"path":"中文 空格.txt","pattern":"Needle","mode":"files"}),
                &c
            )
            .unwrap(),
            "中文 空格.txt"
        );
        assert!(
            grep(&r, &json!({"pattern":"[x]","literal":true}), &c)
                .unwrap()
                .contains("-dash.txt")
        );
        assert!(
            grep(&r, &json!({"pattern":"needle","ignore_case":true}), &c)
                .unwrap()
                .contains("-dash.txt")
        );
        assert_eq!(
            grep(
                &r,
                &json!({"path":"sub/ignored.txt","pattern":"Needle"}),
                &c
            )
            .unwrap(),
            "sub/ignored.txt:1: Needle"
        );
        assert_eq!(
            grep(&r, &json!({"pattern":"never-matches"}), &c).unwrap(),
            "[no results]"
        );
        assert!(grep(&r, &json!({"pattern":"("}), &c).is_err());
        assert_eq!(
            grep(&r, &json!({"path":".git/config","pattern":"Needle"}), &c).unwrap(),
            ".git/config:1: Needle"
        );
        let first = grep(&r, &json!({"pattern":"Needle","limit":1}), &c).unwrap();
        assert!(first.contains("[next offset=1]"));
        let second = grep(&r, &json!({"pattern":"Needle","limit":1,"offset":1}), &c).unwrap();
        assert_ne!(first, second);
        c.store(true, Ordering::Relaxed);
        assert!(grep(&r, &json!({"pattern":"Needle"}), &c).is_err());
    }
    #[test]
    fn globs_and_long_matches() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        assert!(
            find(&r, &json!({"pattern":"**/*.{py,md}"}), &c)
                .unwrap()
                .contains("sub/ok.py")
        );
        assert_eq!(
            find(&r, &json!({"pattern":"sub/*/*.py"}), &c).unwrap(),
            "sub/deep/x.py"
        );
        assert_eq!(
            grep(
                &r,
                &json!({"pattern":"Needle","glob":"sub/*/*.py","mode":"count"}),
                &c
            )
            .unwrap(),
            "sub/deep/x.py: 1"
        );
        fs::write(
            d.path().join("long.txt"),
            format!("{}Needle\n", "字".repeat(400_000)),
        )
        .unwrap();
        let s = grep(&r, &json!({"path":"long.txt","pattern":"Needle"}), &c).unwrap();
        assert!(s.starts_with("long.txt:1:400001:") && s.contains('…') && s.contains("Needle"));
    }
    #[test]
    fn isolated_roots_and_encoding() {
        let (d, _) = setup();
        let skills = d.path().join("skills");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("guide.md"), "Needle").unwrap();
        fs::write(d.path().join("gbk.txt"), [0xc4, 0xe3, 0xba, 0xc3]).unwrap();
        let mut aliases = BTreeMap::new();
        aliases.insert("skills".into(), skills);
        let r = Root::new(d.path(), false, aliases).unwrap();
        let c = AtomicBool::new(false);
        assert_eq!(
            find(&r, &json!({"path":"@skills","pattern":"*.md"}), &c).unwrap(),
            "@skills/guide.md"
        );
        let incomplete = grep(&r, &json!({"pattern":"Needle"}), &c).unwrap_err();
        assert!(incomplete.contains("中文 空格.txt:2: Needle"));
        assert!(incomplete.contains("gbk.txt: invalid UTF-8"));
        assert!(incomplete.contains("@skills/guide.md:1: Needle"));
        assert_eq!(
            grep(
                &r,
                &json!({"path":"gbk.txt","pattern":"你好","encoding":"gbk"}),
                &c
            )
            .unwrap(),
            "gbk.txt:1: 你好"
        );
    }
    #[test]
    fn grouped_text_keeps_paths_at_file_and_page_boundaries() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::write(d.path().join("a.txt"), "hit\nskip\nhit\nhit\n").unwrap();
        fs::write(d.path().join("b.txt"), "hit\n").unwrap();
        let query = json!({"pattern":"^hit$","glob":"[ab].txt"});
        assert_eq!(
            grep(&r, &query, &c).unwrap(),
            "a.txt:1: hit\n  3: hit\n  4: hit\nb.txt:1: hit"
        );
        assert_eq!(
            grep(
                &r,
                &json!({"pattern":"^hit$","glob":"[ab].txt","offset":1,"limit":2}),
                &c
            )
            .unwrap(),
            "a.txt:3: hit\n  4: hit\n[next offset=3]"
        );
        assert_eq!(
            grep(
                &r,
                &json!({"pattern":"^hit$","glob":"[ab].txt","mode":"lines"}),
                &c
            )
            .unwrap(),
            "a.txt:1: hit\na.txt:3: hit\na.txt:4: hit\nb.txt:1: hit"
        );
        let grouped = grep_hits(&r, &query, &c).unwrap();
        let lines = grep_hits(
            &r,
            &json!({"pattern":"^hit$","glob":"[ab].txt","mode":"lines"}),
            &c,
        )
        .unwrap();
        assert_eq!(grouped.items, lines.items);
        assert_eq!(grouped.next, lines.next);

        let mut page = Page::new(0, 10);
        page.grouped = true;
        page.budget = 128;
        assert!(page.push(
            format!("a.txt:1: {}", "x".repeat(200)),
            Some("a.txt"),
            Some(1)
        ));
        assert!(emit(&mut page, "a.txt", 2, "hit", Some(0), false));
        let result = page.finish(&Warnings::default()).unwrap();
        assert!(result.contains("oversized result omitted"));
        assert!(result.ends_with("a.txt:2: hit"));
        fs::write(
            d.path().join("c.txt"),
            format!("hit\n{}hit\n", "x".repeat(1100)),
        )
        .unwrap();
        let long = grep(&r, &json!({"path":"c.txt","pattern":"hit"}), &c).unwrap();
        assert!(long.lines().nth(1).unwrap().starts_with("  2:1101: "));
    }
    #[test]
    fn newline_boundaries_and_context() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::write(d.path().join("cr.txt"), "甲\r乙\r丙\r\n丁\n戊").unwrap();
        assert_eq!(
            grep(&r, &json!({"path":"cr.txt","pattern":"^乙$"}), &c).unwrap(),
            "cr.txt:2: 乙"
        );
        let mut b = Vec::new();
        let mut reader = BufReader::with_capacity(2, Cursor::new(b"a\r\nb\rc\nd"));
        let mut lines = Vec::new();
        while line_bytes(&mut reader, &mut b, &c).unwrap() {
            lines.push(b.clone());
        }
        assert_eq!(
            lines,
            [b"a".to_vec(), b"b".to_vec(), b"c".to_vec(), b"d".to_vec()]
        );
        fs::write(d.path().join("context.txt"), "a\nX\nX\nb\nX\nc\n").unwrap();
        let s = grep(
            &r,
            &json!({"path":"context.txt","pattern":"X","context":1,"mode":"lines"}),
            &c,
        )
        .unwrap();
        assert_eq!(s.lines().count(), 6);
        assert_eq!(s.matches("context.txt:3: X").count(), 1);
    }
    #[test]
    fn scoped_ignores_and_page_ceiling() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        assert!(
            !grep(&r, &json!({"path":"sub","pattern":"Needle"}), &c)
                .unwrap()
                .contains("ignored.txt")
        );
        assert!(
            grep(
                &r,
                &json!({"path":"sub/ignored.txt","pattern":"Needle"}),
                &c
            )
            .unwrap()
            .contains("ignored.txt")
        );
        let mut p = Page::new(1_000_000, 1);
        p.seen = 1_000_000;
        assert!(p.push("one".into(), None, None));
        assert!(!p.push("two".into(), None, None));
        assert!(
            p.finish(&Warnings::default())
                .unwrap()
                .contains("next offset=1000001")
        );
        let project = d.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("inside.txt"), "Needle").unwrap();
        let mut aliases = BTreeMap::new();
        aliases.insert("outer".into(), d.path().to_path_buf());
        let r = Root::new(&project, false, aliases).unwrap();
        let s = grep(&r, &json!({"pattern":"Needle"}), &c).unwrap();
        assert!(s.contains("inside.txt") && !s.contains("中文"));
        let s = grep(&r, &json!({"path":"@outer","pattern":"Needle"}), &c).unwrap();
        assert!(s.contains("inside.txt"));
    }
    #[test]
    fn parallel_order_paging_and_cancel() {
        let d = tempdir().unwrap();
        for i in 0..140 {
            fs::write(d.path().join(format!("{i:03}.txt")), "Needle\n").unwrap();
        }
        let root = Root::new(d.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let parallel = grep(&root, &json!({"pattern":"Needle","limit":140}), &cancel).unwrap();
        let expected: Vec<_> = (0..140).map(|i| format!("{i:03}.txt:1: Needle")).collect();
        assert_eq!(parallel.lines().collect::<Vec<_>>(), expected);
        let page = grep(
            &root,
            &json!({"pattern":"Needle","limit":60,"offset":60}),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            page.lines()
                .filter(|line| !line.starts_with("[next "))
                .collect::<Vec<_>>(),
            expected[60..120]
        );
        let (jobs, _receiver) = std::sync::mpsc::sync_channel(1);
        let (_sender, results) = std::sync::mpsc::sync_channel(1);
        let pool = OpenPool { jobs, results };
        cancel.store(true, Ordering::Relaxed);
        assert!(pool.open(vec![d.path().join("000.txt")], &cancel).is_err());
        assert!(grep(&root, &json!({"pattern":"Needle","limit":140}), &cancel).is_err());
    }

    #[test]
    fn search_options_follow_user_paths_and_limits() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        fs::create_dir(d.path().join("src")).unwrap();
        fs::write(d.path().join("src/Test.rs"), "Needle\n").unwrap();
        for glob in ["./src/*.rs", r".\src\*.rs"] {
            assert_eq!(
                find(&r, &json!({"pattern":glob}), &c).unwrap(),
                "src/Test.rs"
            );
            assert_eq!(
                grep(
                    &r,
                    &json!({"pattern":"Needle","glob":glob,"mode":"files"}),
                    &c
                )
                .unwrap(),
                "src/Test.rs"
            );
        }
        #[cfg(windows)]
        assert_eq!(
            find(&r, &json!({"pattern":"./SRC/*.RS"}), &c).unwrap(),
            "src/Test.rs"
        );
        assert_eq!(
            grep(&r, &json!({"path":"src/Test.rs","pattern":"needle"}), &c).unwrap(),
            "[no results]"
        );
        let f = find(
            &r,
            &json!({"pattern":"*.txt","no_ignore":true,"hidden":true}),
            &c,
        )
        .unwrap();
        let g = grep(
            &r,
            &json!({"pattern":"Needle","no_ignore":true,"hidden":true,"mode":"files"}),
            &c,
        )
        .unwrap();
        assert!(f.contains("sub/ignored.txt") && g.contains("sub/ignored.txt"));
        assert!(!f.contains(".git/") && !g.contains(".git/"));
        assert!(
            !find(&r, &json!({"pattern":"*.txt","no_ignore":true}), &c)
                .unwrap()
                .contains(".hidden.txt")
        );
        assert_eq!(
            grep(
                &r,
                &json!({"path":"中文 空格.txt","pattern":"Needle","context":100,"limit":1000}),
                &c
            )
            .unwrap()
            .lines()
            .count(),
            4
        );
        assert_eq!(
            grep(
                &r,
                &json!({"pattern":"Needle","offset":1000001,"limit":1000}),
                &c
            )
            .unwrap(),
            "[no results]"
        );
        assert!(pattern_ok(&"字".repeat(8192)).is_ok());
        assert!(pattern_ok(&"字".repeat(8193)).is_err());
    }

    #[test]
    fn explicit_utf8_streams_and_binary_is_reported() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        let mut data = b"ordinary line\n".repeat(1_300_000);
        data.extend_from_slice(b"Needle\n");
        fs::write(d.path().join("large.txt"), data).unwrap();
        let result = grep(
            &r,
            &json!({"path":"large.txt","pattern":"Needle","encoding":"utf-8"}),
            &c,
        )
        .unwrap();
        assert_eq!(result, "large.txt:1300001: Needle");
        fs::write(d.path().join("binary.dat"), b"abc\0def").unwrap();
        let err = grep(&r, &json!({"path":"binary.dat","pattern":"absent"}), &c).unwrap_err();
        assert!(err.contains("binary file (NUL)") && err.contains("specify encoding"));
    }

    #[test]
    fn byte_budget_pages_and_warnings() {
        let (d, r) = setup();
        let c = AtomicBool::new(false);
        let lines: Vec<_> = (0..3000).map(|i| format!("命中{i:04} 文字")).collect();
        fs::write(d.path().join("many.txt"), lines.join("\n")).unwrap();
        let mut offset = 0;
        let mut actual = Vec::new();
        loop {
            let page = grep(
                &r,
                &json!({"path":"many.txt","pattern":"命中","limit":usize::MAX,"offset":offset,"mode":"lines"}),
                &c,
            )
            .unwrap();
            assert!(page.len() <= codec::REPLY_BYTES);
            let mut next = None;
            for line in page.lines() {
                if let Some(n) = line
                    .strip_prefix("[next offset=")
                    .and_then(|s| s.strip_suffix(']'))
                {
                    next = Some(n.parse::<usize>().unwrap());
                } else {
                    actual.push(line.to_owned());
                }
            }
            match next {
                Some(n) => {
                    assert!(n > offset);
                    offset = n;
                }
                None => break,
            }
        }
        let expected: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("many.txt:{}: {line}", i + 1))
            .collect();
        assert_eq!(actual, expected);

        let mut warnings = Warnings::default();
        for _ in 0..1000 {
            warnings.add("警告".repeat(5000));
        }
        let mut page = Page::new(0, usize::MAX);
        while page.push("中文".repeat(50), None, None) {}
        let err = page.finish(&warnings).unwrap_err();
        assert!(
            err.len() <= codec::REPLY_BYTES
                && err.contains("1000 skipped or failed")
                && err.contains("next offset=")
        );
        let long_label = format!("{}/file.txt", "路径".repeat(codec::REPLY_BYTES));
        let rows = [
            ("before.txt:1: first".to_owned(), None, None),
            (
                format!("{long_label}:42: match"),
                Some(long_label.as_str()),
                Some(42),
            ),
            ("after.txt:2: last".to_owned(), None, None),
        ];
        let mut pages = Vec::new();
        for offset in 0..3 {
            let mut page = Page::new(offset, 1);
            for (row, label, line) in &rows {
                if !page.push(row.clone(), *label, *line) {
                    break;
                }
            }
            let result = page.finish(&Warnings::default()).unwrap();
            assert!(result.len() <= codec::REPLY_BYTES);
            pages.push(result);
        }
        assert!(pages[0].contains("before.txt") && pages[0].contains("next offset=1"));
        assert!(
            pages[1].contains("oversized result omitted")
                && pages[1].contains("file.txt:42")
                && pages[1].contains("next offset=2")
        );
        assert_eq!(pages[2], "after.txt:2: last");
        let mut warnings = Warnings::default();
        warnings.add(format!("{}: permission denied", "目录".repeat(500)));
        assert!(
            warnings.examples[0].contains("[omitted]")
                && warnings.examples[0].ends_with("permission denied")
        );
    }

    #[test]
    fn oversized_hints_use_source_labels() {
        let directory = format!("{}/actual-dir/", "目录".repeat(codec::REPLY_BYTES));
        let mut page = Page::new(0, 1);
        assert!(page.push(directory, None, None));
        assert_eq!(
            page.finish(&Warnings::default()).unwrap(),
            "[oversized result omitted; filename/location hint: actual-dir]"
        );

        let label = format!("{}/actual.txt", "目录".repeat(codec::REPLY_BYTES));
        let mut page = Page::new(0, 1);
        assert!(emit(&mut page, &label, 17, "line/two", None, false));
        assert_eq!(
            page.finish(&Warnings::default()).unwrap(),
            "[oversized result omitted; filename/location hint: actual.txt:17]"
        );
    }
}

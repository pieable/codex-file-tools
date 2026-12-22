use crate::{codec, fsroot::Root, reader, recall::Recall, search, stat, writer};
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;

pub enum Output {
    Text(String),
    Data(Value),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Data,
    Ref,
}

fn positive(v: &Value, name: &str) -> Result<usize, String> {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("{name} must be a positive integer"))
}

fn recall_call(args: &Value, memory: &mut Recall) -> Result<Output, String> {
    let obj = args.as_object().ok_or("invalid read arguments")?;
    if let Some(stash) = obj.get("stash") {
        if obj.len() != 1 {
            return Err("stash cannot be combined with other arguments".into());
        }
        let text = stash.as_str().ok_or("stash must be a string")?;
        return memory.store(text.to_owned()).map(Output::Data);
    }
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "ref" | "offset" | "budget" | "seek"))
    {
        return Err("invalid recall arguments".into());
    }
    let key = obj
        .get("ref")
        .and_then(Value::as_str)
        .ok_or("ref must be a string")?;
    let offset = match obj.get("offset") {
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("invalid offset")?,
        None => 0,
    };
    let budget = obj
        .get("budget")
        .map(|v| positive(v, "budget"))
        .transpose()?;
    let seek = obj
        .get("seek")
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or("seek must be a nonempty string")
        })
        .transpose()?;
    memory.page(key, offset, budget, seek).map(Output::Data)
}

fn text_call(root: &Root, name: &str, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    match name {
        "read" => reader::read(root, args, cancel),
        "find" => search::find(root, args, cancel),
        "grep" => search::grep(root, args, cancel),
        "edit" => writer::edit(root, args, cancel),
        "write" => writer::write(root, args, cancel),
        _ => Err("unknown tool".into()),
    }
}

fn page_value(hits: &search::Hits) -> Value {
    let mut page = json!({"items": &hits.items});
    if hits.skipped_binary > 0 {
        page["skipped_binary"] =
            json!({"count":hits.skipped_binary,"hint":"Specify encoding if these files are text."});
    }
    if let Some(next) = hits.next {
        page["next"] = next.into();
    }
    page
}

fn verify_stat_paths(
    root: &Root,
    metadata: &[(std::path::PathBuf, std::fs::Metadata)],
    cancel: &AtomicBool,
) -> Result<(), String> {
    for (path, _) in metadata {
        codec::check(cancel)?;
        crate::fsroot::canonical_without_links(path)
            .map_err(|e| format!("{}: canonical verification failed: {e}", root.label(path)))?;
    }
    Ok(())
}

fn read_targets(items: &[Value], n: usize, encoding: Option<&str>) -> Vec<Value> {
    let mut files = Vec::new();
    // Multiple matching lines in one file are distinct locations.
    for item in items.iter().filter(|v| readable(v)) {
        let Some(path) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let start = item.get("line").and_then(Value::as_u64).unwrap_or(1);
        let end = start.saturating_add(n as u64 - 1);
        let mut file = json!({"path":path,"start":start,"end":end});
        // Normal matches include the beginning of their line. On very long
        // lines start at the match so the reader's line limit cannot hide it.
        if let Some(column) = item
            .get("column")
            .and_then(Value::as_u64)
            .filter(|&c| c > 1024)
        {
            file["column"] = column.into();
        }
        if let Some(e) = encoding {
            file["encoding"] = e.into();
        }
        files.push(file);
    }
    files
}

fn readable(item: &Value) -> bool {
    item.get("path").and_then(Value::as_str).is_some()
        && item.get("dir") != Some(&Value::Bool(true))
        && item.get("context") != Some(&Value::Bool(true))
}

fn json_size(value: &Value) -> usize {
    serde_json::to_vec(value).expect("JSON value").len()
}

// The reader budgets characters, while the protocol limits serialized bytes.
// Retry with a smaller budget so the returned continuation remains valid.
pub(crate) fn bounded_read(
    root: &Root,
    files: Vec<Value>,
    cancel: &AtomicBool,
    result: &Value,
) -> Result<(String, Vec<Value>), String> {
    let envelope = json_size(&json!({"result":result,"read":""}));
    let available = codec::REPLY_BYTES.saturating_sub(envelope.saturating_add(32));
    let args = json!({"files":files});
    let mut cap = available.max(1);
    let mut batch = reader::PrivateBatch::load(root, &args, cancel, cap)?;
    loop {
        let mut meta = Vec::new();
        let text = match &mut batch {
            Some(batch) => batch.render(cap, cancel, &mut meta)?,
            None => reader::read_private(root, &args, cancel, cap, Some(&mut meta))?,
        };
        if json_size(&Value::String(text.clone())).saturating_sub(2) <= available {
            return Ok((text, meta));
        }
        if cap == 1 {
            return Err("read metadata exceeds response limit".into());
        }
        cap = (cap / 2).max(1);
    }
}

// Keep each hit in the search page, but read adjacent windows only once.
// If a merged window cannot reach every hit, use the individual reads below.
fn merged_read(
    root: &Root,
    files: &[Value],
    cancel: &AtomicBool,
    result: &Value,
) -> Result<Option<String>, String> {
    let mut merged: Vec<Value> = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let start = file["start"].as_u64().unwrap_or(1);
        let end = file["end"].as_u64().unwrap_or(start);
        let join = merged.last().is_some_and(|last| {
            last["path"] == file["path"]
                && last.get("encoding") == file.get("encoding")
                && files[i - 1]["start"].as_u64().is_some_and(|s| s <= start)
                && last["end"]
                    .as_u64()
                    .is_some_and(|e| start <= e.saturating_add(1))
                && (last["start"] != file["start"]
                    || last.get("column").and_then(Value::as_u64).unwrap_or(1)
                        <= file.get("column").and_then(Value::as_u64).unwrap_or(1))
        });
        if join {
            let last = merged.last_mut().expect("joined window");
            last["end"] = end.max(last["end"].as_u64().unwrap_or(end)).into();
        } else {
            merged.push(file.clone());
        }
    }
    if merged.len() == files.len() {
        return Ok(None);
    }
    let (text, meta) = match bounded_read(root, merged, cancel, result) {
        Ok(read) => read,
        Err(_) => {
            // A merged entry has no one-to-one index in the search page.
            // Retry individual targets so any failure identifies the right hit.
            codec::check(cancel)?;
            return Ok(None);
        }
    };
    // Compact headings refer to merged entries, not to the original hits.
    // Partial reads may stop inside a match even when its first column is visible.
    if text.starts_with(reader::COMPACT_LEGEND)
        || meta.iter().any(|item| {
            item.get("complete") != Some(&Value::Bool(true))
                || item.get("error").is_some()
                || item.get("eof").is_some()
        })
        || meta.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(text))
}

fn with_read(result: Value, text: String) -> Value {
    // Search supplies the read targets in result order, excluding directory
    // and context rows. Compact headings and continuations use that order.
    const SEARCH_LEGEND: &str =
        "#N = Nth result.items file (skip dir/context). next uses its path, encoding and end.\n";
    let text = match text.strip_prefix(reader::COMPACT_LEGEND) {
        Some(rest) => format!("{SEARCH_LEGEND}{rest}"),
        None => text,
    };
    let mut response = json!({"read":null});
    response["read"] = Value::String(text);
    response["result"] = result;
    response
}

fn search_read(
    root: &Root,
    hits: &mut search::Hits,
    offset: usize,
    n: usize,
    encoding: Option<&str>,
    merge: bool,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    loop {
        let mut files = read_targets(&hits.items, n, encoding);
        let positions: Vec<_> = hits
            .items
            .iter()
            .filter(|v| readable(v))
            .map(|v| {
                (
                    v.get("line").and_then(Value::as_u64).unwrap_or(1),
                    v.get("column").and_then(Value::as_u64).unwrap_or(1),
                )
            })
            .collect();
        let result = page_value(hits);
        if files.is_empty() {
            let mut value = json!({"read_skipped":true});
            value["result"] = result;
            if json_size(&value) <= codec::REPLY_BYTES {
                return Ok(value);
            }
            if hits.items.len() <= 1 {
                return Err("search result exceeds response limit; narrow the search".into());
            }
            let keep = hits.items.len() / 2;
            hits.items.truncate(keep);
            hits.next = Some(offset.saturating_add(keep));
            continue;
        }
        if merge && let Some(text) = merged_read(root, &files, cancel, &result)? {
            return Ok(with_read(result, text));
        }
        for _ in 0..2 {
            let (text, meta) = match bounded_read(root, files.clone(), cancel, &result) {
                Ok(read) => read,
                Err(e)
                    if matches!(
                        e.as_str(),
                        "read metadata exceeds response limit" | "reply metadata exceeds limit"
                    ) && hits.items.len() > 1 =>
                {
                    break;
                }
                Err(e) => return Err(e),
            };
            let mut located = true;
            for (i, &(line, column)) in positions.iter().enumerate() {
                let next = meta.get(i).and_then(|m| m.get("next"));
                let before_match = next.is_some_and(|next| {
                    let l = next.get("start").and_then(Value::as_u64).unwrap_or(0);
                    let c = next.get("column").and_then(Value::as_u64).unwrap_or(0);
                    l < line || (l == line && c <= column)
                });
                if before_match {
                    located = false;
                    if column > 1 {
                        files[i]["column"] = column.into();
                    }
                }
            }
            if located {
                return Ok(with_read(result, text));
            }
        }
        if hits.items.len() <= 1 {
            return Err("response limit cannot include the match location".into());
        }
        let keep = (hits.items.len() / 2).max(1);
        hits.items.truncate(keep);
        hits.next = Some(offset.saturating_add(keep));
    }
}

pub fn call(
    root: &Root,
    name: &str,
    args: &Value,
    cancel: &AtomicBool,
    memory: &mut Recall,
) -> Result<Output, String> {
    let obj = args.as_object().ok_or("invalid tool arguments")?;
    if name == "find" && search::find_engine::complex(args) {
        if obj.contains_key("then_read") || obj.get("out").and_then(Value::as_str) == Some("ref") {
            return Err("grouped, summary and batch find cannot use then_read or out ref".into());
        }
        return search::find_engine::structured(root, args, cancel).map(Output::Data);
    }
    if let Some(out @ ("stat" | "sha256")) = obj.get("out").and_then(Value::as_str) {
        if name == "read" {
            let mut base = obj.clone();
            base.remove("out");
            return stat::read(root, &Value::Object(base), out == "sha256", cancel)
                .map(Output::Data);
        }
        if name == "find" && out == "stat" {
            let mut base = obj.clone();
            base.remove("out");
            let offset = base.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let (hits, metadata) = search::find_stat(root, &Value::Object(base), cancel)?;
            let items = hits
                .items
                .iter()
                .zip(metadata.iter())
                .map(|(hit, (_, metadata))| {
                    codec::check(cancel)?;
                    let path = hit
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or("invalid search result")?;
                    stat::info(path, metadata)
                });
            let page = stat::page(items, offset, hits.next)?;
            let count = page["items"]
                .as_array()
                .ok_or("invalid metadata page")?
                .len();
            let selected = metadata
                .get(..count)
                .ok_or("search metadata count mismatch")?;
            verify_stat_paths(root, selected, cancel)?;
            return Ok(Output::Data(page));
        }
        return Err("invalid out for this tool".into());
    }
    if name == "read" && (obj.contains_key("stash") || obj.contains_key("ref")) {
        return recall_call(args, memory);
    }
    let mode = match obj.get("out") {
        None => None,
        Some(v) => Some(match v.as_str() {
            Some("data") if matches!(name, "read" | "find" | "grep" | "edit" | "write") => {
                Mode::Data
            }
            Some("ref") if matches!(name, "read" | "find" | "grep") => Mode::Ref,
            _ => return Err("invalid out for this tool".into()),
        }),
    };
    let then = match obj.get("then_read") {
        None => None,
        Some(v) if mode.is_none() && matches!(name, "find" | "grep" | "edit" | "write") => {
            Some(positive(v, "then_read")?)
        }
        Some(_) => return Err("then_read cannot be combined with out or used on this tool".into()),
    };
    if name == "read" && obj.contains_key("query") {
        if mode == Some(Mode::Ref) || then.is_some() {
            return Err("query cannot be combined with out ref or then_read".into());
        }
        if mode.is_none() {
            return crate::query::read(root, args, cancel).map(Output::Data);
        }
        let mut base = obj.clone();
        base.remove("out");
        return crate::query::read(root, &Value::Object(base), cancel).map(Output::Data);
    }
    if name == "edit" && obj.contains_key("files") {
        return crate::batch::call(root, args, cancel, then);
    }
    if mode.is_none() && then.is_none() {
        return text_call(root, name, args, cancel).map(Output::Text);
    }
    let mut base = obj.clone();
    base.remove("out");
    base.remove("then_read");
    let base = Value::Object(base);
    match name {
        "read" => {
            if mode == Some(Mode::Ref) {
                const SNAPSHOT_BYTES: usize = 256 * 1024;
                // read_private bounds the complete rendered output in bytes.
                let mut meta = Vec::new();
                let text =
                    reader::read_private(root, &base, cancel, SNAPSHOT_BYTES, Some(&mut meta))?;
                let partial = meta
                    .iter()
                    .filter(|item| item.get("next").is_some())
                    .count();
                let source = (partial > 0).then(|| json!({"partial_files":partial}));
                return memory.store_source(text, source).map(Output::Data);
            }
            let mut meta = Vec::new();
            reader::read_private(root, &base, cancel, codec::REPLY_BYTES, Some(&mut meta))?;
            Ok(Output::Data(json!({"items":meta})))
        }
        "find" | "grep" => {
            if mode == Some(Mode::Ref) {
                let (text, source) = search::snapshot_source(root, name, &base, cancel)?;
                return memory.store_source(text, source).map(Output::Data);
            }
            let mut hits = if name == "find" {
                search::find_hits(root, &base, cancel)?
            } else {
                search::grep_hits(root, &base, cancel)?
            };
            if let Some(n) = then {
                // Leave room for the read. The next offset is in search rows,
                // including context rows, so discarded rows remain reachable.
                let offset = base.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let encoding = base.get("encoding").and_then(Value::as_str);
                let result = search_read(root, &mut hits, offset, n, encoding, name == "grep", cancel)
                    .map_err(|e| format!("search succeeded; subsequent read failed (indices count page file hits, skipping dir/context): {e}"))?;
                return Ok(Output::Data(result));
            }
            let page = page_value(&hits);
            Ok(Output::Data(page))
        }
        "edit" | "write" => write_flow(root, name, &base, cancel, then),
        _ => Err("unknown tool".into()),
    }
}

fn write_flow(
    root: &Root,
    name: &str,
    args: &Value,
    cancel: &AtomicBool,
    then: Option<usize>,
) -> Result<Output, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing receipt path")?;
    let echo_path = json_size(&Value::String(path.to_owned())) <= 2048;
    let receipt = if name == "edit" {
        writer::edit_receipt(root, args, cancel)?
    } else {
        writer::write_receipt(root, args, cancel)?
    };
    let mut result = json!({"changed":receipt.changed,"dry_run":receipt.dry_run,
        "line":receipt.line});
    if echo_path {
        result["path"] = path.into();
    } else {
        result["path_omitted"] = true.into();
    }
    if receipt.dry_run {
        result["proposed"] = receipt.rev.clone().into();
    } else {
        result["rev"] = receipt.rev.clone().into();
    }
    let has_warning = receipt.warning.is_some();
    if let Some(w) = receipt.warning {
        if serde_json::to_vec(&w).expect("JSON string").len() <= 2048 {
            result["warning"] = w.into();
        } else {
            let head: String = w.chars().take(140).collect();
            let tail: String = w
                .chars()
                .rev()
                .take(140)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            result["warning"] = format!("{head} [warning shortened] {tail}").into();
            result["warning_shortened"] = true.into();
        }
    }
    if let Some(n) = then {
        if receipt.dry_run || has_warning {
            return Ok(Output::Data(json!({"result":result,"read_skipped":true})));
        }
        let start = if name == "write" { 1 } else { receipt.line };
        let end = start.saturating_add(n - 1);
        let mut file = json!({"path":path,"start":start,"end":end,"rev":receipt.rev});
        if let Some(encoding) = args.get("encoding") {
            file["encoding"] = encoding.clone();
        }
        let (read, _) = bounded_read(root, vec![file], cancel, &result).map_err(|e| {
            format!(
                "write succeeded; changed={} rev={}; subsequent read failed: {e}",
                receipt.changed, receipt.rev
            )
        })?;
        let read = match read.strip_prefix(reader::COMPACT_LEGEND) {
            Some(rest) => format!("#1 = input path. next uses its path, encoding and end.\n{rest}"),
            None => read,
        };
        return Ok(Output::Data(json!({"result":result,"read":read})));
    }
    Ok(Output::Data(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};

    #[test]
    fn bounded_read_preserves_retry_output_for_escaped_text() {
        let (dir, root, cancel, _) = setup();
        fs::write(
            dir.path().join("a"),
            format!("{}\r\n", "\\".repeat(200)).repeat(100),
        )
        .unwrap();
        let result = json!({"items":[]});
        let available = codec::REPLY_BYTES
            .saturating_sub(json_size(&json!({"result":result,"read":""})).saturating_add(32));
        let args = json!({"files":[{"path":"a","start":2}]});
        let mut cap = available.max(1);
        let mut attempts = 0;
        let expected = loop {
            attempts += 1;
            let mut meta = Vec::new();
            let text = reader::read_private(&root, &args, &cancel, cap, Some(&mut meta)).unwrap();
            if json_size(&Value::String(text.clone())).saturating_sub(2) <= available {
                break (text, meta);
            }
            cap = (cap / 2).max(1);
        };
        assert!(attempts > 1);
        assert_eq!(
            bounded_read(
                &root,
                args["files"].as_array().unwrap().clone(),
                &cancel,
                &result
            )
            .unwrap(),
            expected
        );
    }

    #[test]
    fn query_without_out_matches_explicit_data() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("rows.jsonl"), "{\"n\":1}\n{\"n\":2}\n").unwrap();
        let args = json!({"files":["rows.jsonl"],"query":{"select":["n"]}});
        let mut explicit = args.clone();
        explicit["out"] = "data".into();
        let implicit = data(call(&root, "read", &args, &cancel, &mut memory).unwrap());
        let explicit = data(call(&root, "read", &explicit, &cancel, &mut memory).unwrap());
        assert_eq!(implicit, explicit);
        let mut invalid = args;
        invalid["out"] = "ref".into();
        assert!(call(&root, "read", &invalid, &cancel, &mut memory).is_err());
    }

    #[test]
    fn stat_find_pages_and_read_modes() {
        let (dir, root, cancel, mut memory) = setup();
        for n in 0..40 {
            fs::write(dir.path().join(format!("{n:02}.txt")), "abc").unwrap();
        }
        let mut offset = 0;
        let mut count = 0;
        let mut paths = std::collections::BTreeSet::new();
        loop {
            let page = data(
                call(
                    &root,
                    "find",
                    &json!({"pattern":"*.txt","out":"stat","offset":offset,"limit":40}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            assert!(json_size(&page) <= codec::REPLY_BYTES);
            let items = page["items"].as_array().unwrap();
            for item in items {
                assert_eq!(item["kind"], "file");
                assert_eq!(item["bytes"], 3);
                assert!(item.get("mtime_ms").is_some());
                let path = item["path"].as_str().unwrap();
                assert!(paths.insert(path.to_owned()));
                let text = reader::read_private(
                    &root,
                    &json!({"files":[path]}),
                    &cancel,
                    codec::REPLY_BYTES,
                    None,
                )
                .unwrap();
                assert!(text.contains("abc"));
            }
            count += items.len();
            match page.get("next").and_then(Value::as_u64) {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(count, 40);
        assert_eq!(paths.len(), 40);
        assert!(
            call(
                &root,
                "read",
                &json!({"files":[{"path":"00.txt","start":1}],"out":"stat"}),
                &cancel,
                &mut memory
            )
            .is_err()
        );
        assert!(
            call(
                &root,
                "find",
                &json!({"out":"stat","then_read":1}),
                &cancel,
                &mut memory
            )
            .is_err()
        );
    }

    #[test]
    fn stat_find_checks_only_final_byte_bounded_page() {
        let (dir, root, cancel, mut memory) = setup();
        for n in 0..400 {
            fs::write(dir.path().join(format!("{n:03}")), "x".repeat(n % 9 + 1)).unwrap();
        }
        let args = json!({"out":"stat","offset":7,"limit":1000});
        let page = data(call(&root, "find", &args, &cancel, &mut memory).unwrap());
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty() && items.len() < 400 - 7);
        assert_eq!(page["next"], 7 + items.len());
        for (i, item) in items.iter().enumerate() {
            let name = format!("{:03}", i + 7);
            assert_eq!(item["path"], name);
            assert_eq!(item["bytes"], (i + 7) % 9 + 1);
        }
        let missing = dir.path().join("missing");
        let metadata = fs::metadata(dir.path().join("007")).unwrap();
        assert!(
            verify_stat_paths(&root, &[(missing, metadata)], &cancel)
                .unwrap_err()
                .contains("canonical verification failed")
        );
    }

    fn setup() -> (tempfile::TempDir, Root, AtomicBool, Recall) {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        (dir, root, AtomicBool::new(false), Recall::default())
    }

    fn data(output: Output) -> Value {
        match output {
            Output::Data(v) => v,
            Output::Text(_) => panic!("expected structured output"),
        }
    }

    #[test]
    fn recall_and_extension_validation() {
        let (dir, root, cancel, mut memory) = setup();
        let stored = data(
            call(
                &root,
                "read",
                &json!({"stash":"甲🙂\n乙"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let page = data(
            call(
                &root,
                "read",
                &json!({"ref":stored["ref"],"budget":3}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(page["text"], "甲");
        assert_eq!(page["next"], 3);
        for args in [
            json!({"stash":"x","files":["x"]}),
            json!({"ref":"x","offset":-1}),
            json!({"ref":"x","budget":0}),
            json!({"files":["x"],"then_read":1}),
        ] {
            assert!(call(&root, "read", &args, &cancel, &mut memory).is_err());
        }
        for args in [
            json!({"path":"x","text":"bad","out":"data","then_read":1}),
            json!({"path":"x","text":"bad","then_read":0}),
            json!({"path":"x","text":"bad","out":"ref"}),
            json!({"path":"x","text":"bad","then_read":1.5}),
        ] {
            assert!(call(&root, "write", &args, &cancel, &mut memory).is_err());
        }
        assert!(!dir.path().join("x").exists());
    }

    #[test]
    fn search_to_read_and_frozen_page() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("a.txt"), "first\nneedle\nthird\n").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"needle","context":1,"then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(out["read"].as_str().unwrap().contains("needle"));
        assert!(!out["read"].as_str().unwrap().contains("third"));
        let empty = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"absent","then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(empty["read_skipped"], true);
        let frozen = data(
            call(
                &root,
                "find",
                &json!({"pattern":"*.txt","out":"ref"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        fs::remove_file(dir.path().join("a.txt")).unwrap();
        let page = data(
            call(
                &root,
                "read",
                &json!({"ref":frozen["ref"]}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(page["text"].as_str().unwrap().contains("a.txt"));
    }

    #[test]
    fn grep_snapshot_retains_original_hits_and_continuation() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("a.txt"), "needle original\nneedle second\n").unwrap();
        let frozen = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"needle","limit":1,"out":"ref"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        fs::write(dir.path().join("a.txt"), "replacement\n").unwrap();
        let page = data(
            call(
                &root,
                "read",
                &json!({"ref":frozen["ref"]}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let text = page["text"].as_str().unwrap();
        assert!(text.contains("needle original") && text.contains("next offset=1"));
        assert!(!text.contains("replacement"));
    }

    #[test]
    fn directory_only_and_large_pages_resume() {
        let (dir, root, cancel, mut memory) = setup();
        fs::create_dir(dir.path().join("folder")).unwrap();
        let dirs =
            data(call(&root, "find", &json!({"then_read":1}), &cancel, &mut memory).unwrap());
        assert_eq!(dirs["read_skipped"], true);
        for i in 0..40 {
            fs::write(dir.path().join(format!("{i:02}.txt")), "hello\n").unwrap();
        }
        let first = data(
            call(
                &root,
                "find",
                &json!({"pattern":"*.txt","then_read":1,"limit":35}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let next = first["result"]["next"].as_u64().unwrap();
        let items = first["result"]["items"].as_array().unwrap();
        assert_eq!(next as usize, items.len());
        assert_eq!(items.len(), 35);
        assert!(first["read"].as_str().unwrap().contains("hello"));
        assert!(json_size(&first) <= codec::REPLY_BYTES);
        let second = data(
            call(
                &root,
                "find",
                &json!({"pattern":"*.txt","offset":next,"out":"data"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(items.len() + second["items"].as_array().unwrap().len(), 40);
    }

    #[test]
    fn long_match_is_visible_in_followup() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(
            dir.path().join("long.txt"),
            format!("{}needle\n", "x".repeat(9000)),
        )
        .unwrap();
        for mode in ["lines", "files", "count"] {
            let out = data(
                call(
                    &root,
                    "grep",
                    &json!({"pattern":"needle","mode":mode,"then_read":1}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            assert!(out["read"].as_str().unwrap().contains("needle"), "{mode}");
        }
        fs::write(dir.path().join("long.txt"), "prefix needle suffix\n").unwrap();
        for mode in ["lines", "files", "count"] {
            let out = data(
                call(
                    &root,
                    "grep",
                    &json!({"pattern":"needle","mode":mode,"then_read":1}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            assert!(
                out["read"].as_str().unwrap().contains("prefix needle"),
                "{mode}"
            );
        }
    }

    #[test]
    fn grep_reads_adjacent_windows_once_and_keeps_hits() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(
            dir.path().join("a.txt"),
            "hit one\nhit two\nthree\nfour\nhit five\n",
        )
        .unwrap();
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"hit","then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(out["result"]["items"].as_array().unwrap().len(), 3);
        let lines: Vec<_> = out["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["line"].as_u64().unwrap())
            .collect();
        assert_eq!(lines, [1, 2, 5]);
        let read = out["read"].as_str().unwrap();
        assert_eq!(read.matches("rev=").count(), 2);
        for hit in ["hit one", "hit two", "hit five"] {
            assert_eq!(read.matches(hit).count(), 1);
        }
        fs::write(
            dir.path().join("a.txt"),
            format!("hit one\n{}hit two\n", "x".repeat(9000)),
        )
        .unwrap();
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"hit","then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let read = out["read"].as_str().unwrap();
        assert!(read.contains("hit one") && read.contains("hit two"));
        fs::write(
            dir.path().join("a.txt"),
            format!("hit one{}\nhit two\n", "x".repeat(9000)),
        )
        .unwrap();
        let files = vec![
            json!({"path":"a.txt","start":1,"end":2}),
            json!({"path":"a.txt","start":2,"end":3}),
        ];
        assert!(
            merged_read(&root, &files, &cancel, &json!({}))
                .unwrap()
                .is_none()
        );
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"hit","then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let read = out["read"].as_str().unwrap();
        assert!(read.contains("hit one") && read.contains("hit two"));
        assert!(
            merged_read(
                &root,
                &[files[1].clone(), files[0].clone()],
                &cancel,
                &json!({})
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn grep_partial_matches_and_compact_headings_keep_original_hits() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(
            dir.path().join("a.txt"),
            format!("needle A\n{}needle B\n", "x".repeat(4095)),
        )
        .unwrap();
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"needle","then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(out["read"].as_str().unwrap().contains("needle B"));
        fs::remove_file(dir.path().join("a.txt")).unwrap();
        let nested = dir
            .path()
            .join("a".repeat(100))
            .join("b".repeat(100))
            .join("c".repeat(100));
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("a.txt"), "needle A\nneedle B\n").unwrap();
        fs::write(dir.path().join("z.txt"), "needle C\n").unwrap();
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"needle","then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let items = out["result"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        let read = out["read"].as_str().unwrap();
        for (i, item) in items.iter().enumerate() {
            let expected = if item["path"].as_str().unwrap().ends_with("z.txt") {
                "needle C"
            } else if item["line"] == 1 {
                "needle A"
            } else {
                "needle B"
            };
            let heading = format!("#{} rev=", i + 1);
            let section = read
                .split_once(&heading)
                .unwrap()
                .1
                .split("\n#")
                .next()
                .unwrap();
            assert!(section.contains(expected), "{heading}: {section}");
        }
    }

    #[test]
    fn compact_followup_indices_skip_context_and_directories() {
        let (dir, root, cancel, _) = setup();
        let relative = format!(
            "{}/{}/{}",
            "a".repeat(100),
            "b".repeat(100),
            "c".repeat(100)
        );
        fs::create_dir_all(dir.path().join(&relative)).unwrap();
        let first = format!("{relative}/first.txt");
        let second = format!("{relative}/second.txt");
        fs::write(
            dir.path().join(&first),
            format!("FIRST {}\n", "x".repeat(9000)),
        )
        .unwrap();
        fs::write(dir.path().join(&second), "SECOND\n").unwrap();
        let mut hits = search::Hits {
            skipped_binary: 0,
            items: vec![
                json!({"path":relative,"dir":true}),
                json!({"path":first,"line":1,"context":true}),
                json!({"path":first,"line":1}),
                json!({"path":second,"line":1,"context":true}),
                json!({"path":second,"line":1}),
            ],
            next: Some(5),
        };
        let out = search_read(&root, &mut hits, 0, 1, None, false, &cancel).unwrap();
        let read = out["read"].as_str().unwrap();
        assert!(read.starts_with("#N = Nth result.items file (skip dir/context)"));
        assert!(
            read.split_once("#1 rev=")
                .unwrap()
                .1
                .split("\n#2")
                .next()
                .unwrap()
                .contains("FIRST")
        );
        assert!(read.split_once("#2 rev=").unwrap().1.contains("SECOND"));
        assert_eq!(out["result"]["next"], 5);
        assert!(json_size(&out) <= codec::REPLY_BYTES);
    }

    #[test]
    fn snapshots_report_unreceived_source_on_seek_miss() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("a.txt"), "first needle\nsecond needle\n").unwrap();
        fs::write(dir.path().join("b.bin"), [0, 1, 2]).unwrap();
        for (name, args) in [
            ("find", json!({"limit":1,"out":"ref"})),
            ("grep", json!({"pattern":"needle","limit":1,"out":"ref"})),
            ("read", json!({"files":["a.txt"],"budget":3,"out":"ref"})),
        ] {
            let saved = data(call(&root, name, &args, &cancel, &mut memory).unwrap());
            assert!(saved.get("source").is_some(), "{name}: {saved}");
            let page = data(
                call(
                    &root,
                    "read",
                    &json!({"ref":saved["ref"],"seek":"absent token"}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            assert_eq!(page["matched"], false);
            assert_eq!(page["source"], saved["source"]);
            assert!(page.get("next").is_none());
            let first = data(
                call(
                    &root,
                    "read",
                    &json!({"ref":saved["ref"],"budget":1}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            assert_eq!(first["source"], saved["source"]);
            assert!(first["next"].as_u64().is_some());
            assert!(json_size(&first) <= codec::REPLY_BYTES);
        }
        let saved = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"absent token","out":"ref"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(saved["source"]["skipped_binary"], 1);
        let complete = data(
            call(
                &root,
                "read",
                &json!({"stash":"complete"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(complete.get("source").is_none());
        let full = data(
            call(
                &root,
                "read",
                &json!({"files":["a.txt"],"out":"ref"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(full.get("source").is_none());
    }

    #[test]
    fn read_snapshot_caps_rendered_utf8_bytes() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("wide.txt"), "汉🙂\n".repeat(100_000)).unwrap();
        let args = json!({"files":["wide.txt"],"out":"ref"});
        let saved = data(call(&root, "read", &args, &cancel, &mut memory).unwrap());
        assert!(saved["bytes"].as_u64().unwrap() <= 256 * 1024);
        assert_eq!(saved["source"]["partial_files"], 1);
        let mut meta = Vec::new();
        let rendered = reader::read_private(
            &root,
            &json!({"files":["wide.txt"]}),
            &cancel,
            256,
            Some(&mut meta),
        )
        .unwrap();
        assert!(rendered.len() <= 256);
        assert!(meta[0].get("next").is_some());
    }

    #[test]
    fn followup_failure_and_escaped_content_respect_response_limit() {
        let (dir, root, cancel, mut memory) = setup();
        fs::write(dir.path().join("binary"), [0, 1, 2]).unwrap();
        let error = call(
            &root,
            "find",
            &json!({"pattern":"binary","then_read":1}),
            &cancel,
            &mut memory,
        )
        .err()
        .unwrap();
        assert!(error.contains("search succeeded") && error.contains("read failed"));
        fs::write(dir.path().join("quotes"), "\"\\".repeat(30_000)).unwrap();
        let out = data(
            call(
                &root,
                "find",
                &json!({"pattern":"quotes","then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(json_size(&out) <= codec::REPLY_BYTES);
        assert!(out["read"].as_str().unwrap().contains('"'));
    }

    #[test]
    fn failed_batches_do_not_expose_successful_file_content() {
        let (dir, root, cancel, mut memory) = setup();
        let secret = "PRIVATE_SENTINEL_742";
        fs::write(dir.path().join("00.txt"), secret).unwrap();
        fs::write(dir.path().join("01.txt"), [0, 1, 2]).unwrap();
        for mode in ["data", "ref"] {
            let err = call(
                &root,
                "read",
                &json!({"files":["00.txt","01.txt"],"out":mode}),
                &cancel,
                &mut memory,
            )
            .err()
            .unwrap();
            assert!(!err.contains(secret), "{mode}: {err}");
        }
        let err = call(
            &root,
            "find",
            &json!({"pattern":"*.txt","then_read":1}),
            &cancel,
            &mut memory,
        )
        .err()
        .unwrap();
        assert!(!err.contains(secret), "{err}");
    }

    #[test]
    fn every_followup_target_includes_a_match_and_pages_resume() {
        let (dir, root, cancel, mut memory) = setup();
        for i in 0..32 {
            let path = format!("文件-{i:02}-{}.txt", "长".repeat(20));
            fs::write(
                dir.path().join(path),
                format!("{}NEEDLE{i}\n", "\"\\".repeat(250)),
            )
            .unwrap();
        }
        let mut offset = 0;
        let mut total = 0;
        loop {
            let out = data(
                call(
                    &root,
                    "grep",
                    &json!({"pattern":"NEEDLE","then_read":1,"limit":32,"offset":offset}),
                    &cancel,
                    &mut memory,
                )
                .unwrap(),
            );
            let count = out["result"]["items"].as_array().unwrap().len();
            assert_eq!(
                out["read"].as_str().unwrap().matches("NEEDLE").count(),
                count
            );
            assert!(json_size(&out) <= codec::REPLY_BYTES);
            total += count;
            match out["result"].get("next").and_then(Value::as_u64) {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(total, 32);
    }

    #[test]
    fn followup_can_include_more_than_32_short_targets() {
        let (dir, root, cancel, mut memory) = setup();
        for i in 0..70 {
            fs::write(dir.path().join(format!("{i:02}.txt")), "NEEDLE\n").unwrap();
        }
        let out = data(
            call(
                &root,
                "grep",
                &json!({"pattern":"NEEDLE","then_read":1,"limit":70}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(out["result"]["items"].as_array().unwrap().len(), 70);
        assert_eq!(out["read"].as_str().unwrap().matches("NEEDLE").count(), 70);
        assert!(json_size(&out) <= codec::REPLY_BYTES);
    }

    #[test]
    fn unreadable_directory_page_keeps_cursor_and_fits() {
        let (_, root, cancel, _) = setup();
        let mut hits = search::Hits {
            skipped_binary: 0,
            items: (0..32)
                .map(|i| json!({"path":format!("{i}-{}", "\\\"".repeat(700)),"dir":true}))
                .collect(),
            next: None,
        };
        let out = search_read(&root, &mut hits, 100, 1, None, false, &cancel).unwrap();
        assert_eq!(out["read_skipped"], true);
        assert!(json_size(&out) <= codec::REPLY_BYTES);
        assert!(hits.items.len() < 32);
        assert_eq!(hits.next, Some(100 + hits.items.len()));
    }

    #[test]
    fn recall_seek_validation_and_match() {
        let (_dir, root, cancel, mut memory) = setup();
        let saved = data(
            call(
                &root,
                "read",
                &json!({"stash":"prefix\nERROR here\nERROR again"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        let found = data(
            call(
                &root,
                "read",
                &json!({"ref":saved["ref"],"seek":"ERROR","budget":8}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(found["text"].as_str().unwrap().starts_with("ERROR"));
        assert_eq!(found["offset"], 7);
        let second = data(
            call(
                &root,
                "read",
                &json!({"ref":saved["ref"],"seek":"ERROR","offset":found["next"]}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(second["text"].as_str().unwrap().starts_with("ERROR again"));
        assert_eq!(second["offset"], 18);
        let missing = data(
            call(
                &root,
                "read",
                &json!({"ref":saved["ref"],"seek":"absent"}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(missing["matched"], false);
        for args in [
            json!({"ref":saved["ref"],"seek":""}),
            json!({"ref":saved["ref"],"seek":42}),
            json!({"stash":"x","seek":"x"}),
        ] {
            assert!(call(&root, "read", &args, &cancel, &mut memory).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn write_then_read_uses_committed_revision_and_skips_dry_run() {
        let (dir, root, cancel, mut memory) = setup();
        let created = data(
            call(
                &root,
                "write",
                &json!({"path":"x","text":"one\ntwo\nthree","then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert!(created["read"].as_str().unwrap().contains("two"));
        assert!(!created["read"].as_str().unwrap().contains("three"));
        let rev = created["result"]["rev"].clone();
        let dry = data(
            call(
                &root,
                "edit",
                &json!({"path":"x","old":"two","new":"TWO","rev":rev,"dry_run":true,"then_read":2}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(dry["read_skipped"], true);
        assert!(dry["result"].get("proposed").is_some());
        assert!(dry["result"].get("rev").is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join("x")).unwrap(),
            "one\ntwo\nthree"
        );
        let edited = data(
            call(
                &root,
                "edit",
                &json!({"path":"x","old":"two","new":"TWO","rev":rev,"then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(edited["result"]["line"], 2);
        assert!(edited["read"].as_str().unwrap().contains("TWO"));
        assert_eq!(
            fs::read_to_string(dir.path().join("x")).unwrap(),
            "one\nTWO\nthree"
        );
        let unchanged = data(
            call(
                &root,
                "edit",
                &json!({"path":"x","old":"TWO","new":"TWO","then_read":1}),
                &cancel,
                &mut memory,
            )
            .unwrap(),
        );
        assert_eq!(unchanged["result"]["changed"], false);
        assert!(unchanged["read"].as_str().unwrap().contains("TWO"));
        assert!(
            call(
                &root,
                "edit",
                &json!({"path":"x","old":"missing","new":"x","then_read":1}),
                &cancel,
                &mut memory
            )
            .is_err()
        );
    }
}

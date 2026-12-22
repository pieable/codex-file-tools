use crate::{
    flow::{Output, bounded_read},
    fsroot::Root,
    writer::{self, Replacement, Step},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;

struct Group<'a> {
    path: &'a str,
    indices: Vec<usize>,
    edits: Vec<Replacement<'a>>,
}

fn groups(args: &Value) -> Result<(Vec<Group<'_>>, bool), String> {
    let obj = args.as_object().ok_or("invalid batch arguments")?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "files" | "dry_run" | "then_read" | "out"))
    {
        return Err("files cannot be combined with single-file arguments".into());
    }
    let dry = obj
        .get("dry_run")
        .map(|v| v.as_bool().ok_or("invalid dry_run"))
        .transpose()?
        .unwrap_or(false);
    let rows = obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or("files must be an array")?;
    if !(1..=64).contains(&rows.len()) {
        return Err("files must contain 1..64 rows".into());
    }
    let mut groups: Vec<Group<'_>> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let invalid = || format!("row {}: expected [path,old,new,count?]", i + 1);
        let row = row
            .as_array()
            .filter(|r| (3..=4).contains(&r.len()))
            .ok_or_else(invalid)?;
        let path = row[0]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let old = row[1]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let new = row[2].as_str().ok_or_else(invalid)?;
        let step = match row.get(3) {
            Some(v) => Step::deserialize(v).map_err(|_| invalid())?,
            None => Step::Count(1),
        };
        if matches!(step, Step::Count(0)) {
            return Err(invalid());
        }
        let index = groups
            .iter()
            .position(|g| g.path == path)
            .unwrap_or_else(|| {
                groups.push(Group {
                    path,
                    indices: Vec::new(),
                    edits: Vec::new(),
                });
                groups.len() - 1
            });
        groups[index].indices.push(i + 1);
        groups[index].edits.push(Replacement::new(old, new, step));
    }
    Ok((groups, dry))
}

fn read_targets(
    groups: &[Group<'_>],
    receipts: &[(writer::Receipt, Option<String>)],
    n: usize,
) -> Vec<Value> {
    groups.iter().zip(receipts).map(|(g, (receipt, _))| {
        json!({"path":g.path,"start":receipt.line,"end":receipt.line.saturating_add(n - 1),"rev":receipt.rev})
    }).collect()
}

fn shorten(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    format!("{} [shortened]", &text[..text.floor_char_boundary(limit)])
}

fn map_read(read: String, mapped: bool) -> (String, bool) {
    if mapped && let Some(rest) = read.strip_prefix(crate::reader::COMPACT_LEGEND) {
        (
            format!(
                "#N refers to original files row read_rows[N-1]; use its path for next.\n{rest}"
            ),
            true,
        )
    } else {
        (read, false)
    }
}

pub fn call(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    then: Option<usize>,
) -> Result<Output, String> {
    call_with(root, args, cancel, then, writer::edit_group)
}

fn call_with(
    root: &Root,
    args: &Value,
    cancel: &AtomicBool,
    then: Option<usize>,
    mut edit: impl FnMut(
        &Root,
        &str,
        &[Replacement<'_>],
        bool,
        &AtomicBool,
    ) -> Result<writer::Receipt, String>,
) -> Result<Output, String> {
    let (groups, dry) = groups(args)?;
    let mut receipts = Vec::new();
    let mut saved = 0;
    let mut warnings = Vec::new();
    let mut warning_budget = 1024usize;
    let mut completed: Vec<usize> = Vec::new();
    for (group, g) in groups.iter().enumerate() {
        let remaining = || {
            groups[group + 1..]
                .iter()
                .flat_map(|g| g.indices.iter())
                .copied()
                .collect::<Vec<_>>()
        };
        let receipt = match edit(root, g.path, &g.edits, dry, cancel) {
            Ok(r) => r,
            Err(e) => {
                let remaining = remaining();
                let status = if dry {
                    "dry run, nothing written".to_owned()
                } else {
                    format!("saved {saved}")
                };
                let mut diagnostic = format!(
                    "batch stopped: completed rows {completed:?} ({status}); failed group rows {:?} (edit numbers follow this order); not attempted {remaining:?}: {e}{}",
                    g.indices,
                    if warnings.is_empty() {
                        String::new()
                    } else {
                        "; warnings on completed groups".into()
                    }
                );
                if let Some(n) = then
                    && !dry
                    && !receipts.is_empty()
                    && warnings.is_empty()
                    && crate::codec::check(cancel).is_ok()
                {
                    let rows: Vec<_> = groups[..group].iter().map(|g| g.indices[0]).collect();
                    let mapped = rows.iter().enumerate().any(|(i, &row)| row != i + 1);
                    let envelope = json!({"diagnostic":diagnostic,"read_rows":rows});
                    if serde_json::to_vec(&envelope).unwrap().len()
                        > crate::codec::REPLY_BYTES - 1400
                    {
                        return Err(diagnostic);
                    }
                    match bounded_read(
                        root,
                        read_targets(&groups[..group], &receipts, n),
                        cancel,
                        &envelope,
                    ) {
                        Ok((read, _)) => {
                            let (read, compact_mapped) = map_read(read, mapped);
                            diagnostic.push_str("\nReadback of completed files");
                            if compact_mapped {
                                diagnostic.push_str(&format!(" (read_rows={})", json!(rows)));
                            }
                            diagnostic.push_str(":\n");
                            diagnostic.push_str(&read);
                        }
                        Err(error) => {
                            diagnostic.push_str(&format!(
                                "\nCompleted files readback failed (read_rows={}): {}",
                                json!(rows),
                                shorten(&error, 1000)
                            ));
                        }
                    }
                }
                return Err(diagnostic);
            }
        };
        saved += usize::from(receipt.changed);
        completed.extend(&g.indices);
        if let Some(error) = receipt.committed_error {
            return Err(format!(
                "batch stopped: completed rows {completed:?} (saved {saved}); committed group rows {:?}, rev={}; verify file and recovery before continuing: {error}; not attempted {:?}",
                g.indices,
                receipt.rev,
                remaining()
            ));
        }
        let warning = receipt.warning.as_deref().map(|w| {
            let size = serde_json::to_vec(w).expect("JSON string").len();
            if size <= 128 && size <= warning_budget {
                warning_budget -= size;
                w.to_owned()
            } else {
                "saved with warning; detail omitted".to_owned()
            }
        });
        if let Some(w) = &warning {
            warnings.push(format!("row {}: {w}", g.indices[0]));
        }
        receipts.push((receipt, warning));
    }
    let summary = if dry {
        format!(
            "dry run: {} files, {} edits",
            groups.len(),
            args["files"].as_array().unwrap().len()
        )
    } else {
        format!(
            "saved {saved}, unchanged {} ({} files, {} edits)",
            groups.len() - saved,
            groups.len(),
            args["files"].as_array().unwrap().len()
        )
    };
    if args.get("out").is_none() && then.is_none() {
        return Ok(Output::Text(if warnings.is_empty() {
            summary
        } else {
            format!("{summary}; {}", warnings.join("; "))
        }));
    }
    let mut result = json!({"saved":saved,"unchanged":if dry { 0 } else { groups.len() - saved }});
    if dry {
        result["dry_run"] = true.into();
    }
    if args.get("out").is_some() || !warnings.is_empty() {
        let mut files = Vec::with_capacity(groups.len());
        for (g, (receipt, warning)) in groups.iter().zip(&receipts) {
            let mut file =
                json!({"indices":g.indices,"line":receipt.line,"changed":receipt.changed});
            file[if dry { "proposed" } else { "rev" }] = receipt.rev.clone().into();
            if let Some(w) = warning {
                file["warning"] = w.clone().into();
            }
            files.push(file);
        }
        result["files"] = files.into();
    }
    if let Some(n) = then {
        if dry || !warnings.is_empty() {
            return Ok(Output::Data(json!({"result":result,"read_skipped":true})));
        }
        let reads = read_targets(&groups, &receipts, n);
        let grouped = groups.len() != args["files"].as_array().unwrap().len();
        if grouped {
            result["read_rows"] = json!(groups.iter().map(|g| g.indices[0]).collect::<Vec<_>>());
        }
        let (read, _) = bounded_read(root, reads, cancel, &result).map_err(|e| {
            if grouped {
                format!("batch completed; subsequent read failed (read_rows maps read entries to original files rows {}): {e}", result["read_rows"])
            } else {
                format!("batch completed; subsequent read failed: {e}")
            }
        })?;
        let (read, compact_mapped) = map_read(read, grouped);
        if !compact_mapped {
            result.as_object_mut().unwrap().remove("read_rows");
        }
        return Ok(Output::Data(json!({"result":result,"read":read})));
    }
    Ok(Output::Data(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn reads_back_full_batch_and_reports_partial_progress() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let paths: Vec<_> = (0..64)
            .map(|i| format!("f{i:02}_{}", "长".repeat(60)))
            .collect();
        for path in &paths {
            fs::write(dir.path().join(path), "old\n").unwrap();
        }
        let rows: Vec<_> = paths
            .iter()
            .map(|path| json!([path, "old", "new \"quoted\"\nnext"]))
            .collect();
        let args = json!({"files":rows,"then_read":2});
        let mut dry = args.clone();
        dry["dry_run"] = true.into();
        let Output::Data(data) = call(&root, &dry, &cancel, Some(2)).unwrap() else {
            panic!("expected data");
        };
        assert_eq!(data["read_skipped"], true);
        for path in &paths {
            assert_eq!(fs::read_to_string(dir.path().join(path)).unwrap(), "old\n");
        }
        let mut with_receipts = args.clone();
        with_receipts["out"] = "data".into();
        let Output::Data(data) = call(&root, &with_receipts, &cancel, Some(2)).unwrap() else {
            panic!("expected data");
        };
        assert_eq!(data["result"]["saved"], 64);
        assert_eq!(data["result"]["files"].as_array().unwrap().len(), 64);
        let read = data["read"].as_str().unwrap();
        assert_eq!(read.matches("quoted").count(), 64, "{read}");
        assert!(serde_json::to_vec(&data).unwrap().len() <= crate::codec::REPLY_BYTES);
        for path in &paths {
            assert_eq!(
                fs::read_to_string(dir.path().join(path)).unwrap(),
                "new \"quoted\"\nnext\n"
            );
        }
        let mut failure = args;
        failure["files"][40][1] = "missing".into();
        for path in &paths {
            fs::write(dir.path().join(path), "old\n").unwrap();
        }
        let error = call(&root, &failure, &cancel, Some(2)).err().unwrap();
        assert!(
            error.contains("saved 40") && error.contains("failed group rows [41]"),
            "{error}"
        );
        assert!(error.contains("Readback of completed files"), "{error}");
        assert_eq!(error.matches("quoted").count(), 40, "{error}");
        for (i, path) in paths.iter().enumerate() {
            let expected = if i < 40 {
                "new \"quoted\"\nnext\n"
            } else {
                "old\n"
            };
            assert_eq!(fs::read_to_string(dir.path().join(path)).unwrap(), expected);
        }
    }

    #[test]
    fn validates_all_rows_and_groups_by_exact_path() {
        let args = json!({"files":[["a","x","y"],["b","q","r"],["a","z","w",2]]});
        let (groups, _) = groups(&args).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].indices, [1, 3]);
        assert!(matches!(groups[0].edits[1].step, Step::Count(2)));
        for bad in [
            json!({"files":[]}),
            json!({"files":[["a","x","y"],["b","","z"]]}),
            json!({"files":[["a","x","y",0]]}),
            json!({"files":[["a","x","y",null]]}),
            json!({"files":[["a","x","y"]],"rev":"abc"}),
            json!({"files":[["a","x","y"]],"dry_run":1}),
        ] {
            assert!(super::groups(&bad).is_err(), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn commits_groups_once_and_stops_after_failure() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        for (name, text) in [("a", "x z"), ("b", "b"), ("c", "c")] {
            fs::write(dir.path().join(name), text).unwrap();
        }
        let args = json!({"files":[["a","x","z"],["b","missing","q"],["a","z","w"],["c","c","d"]]});
        let mut dry = args.clone();
        dry["dry_run"] = true.into();
        let error = call(&root, &dry, &cancel, None).err().unwrap();
        assert!(error.contains("completed rows [1, 3] (dry run, nothing written)"));
        assert!(error.contains("failed group rows [2]") && error.contains("not attempted [4]"));
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "x z");
        let err = call(&root, &args, &cancel, None).err().unwrap();
        assert!(err.contains("completed rows [1, 3]") && err.contains("failed group rows [2]"));
        assert!(err.contains("not attempted [4]"));
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "z w");
        assert_eq!(fs::read_to_string(dir.path().join("c")).unwrap(), "c");
    }

    #[cfg(windows)]
    #[test]
    fn committed_cleanup_failure_stops_without_suggesting_retry() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        for path in ["a", "b", "c"] {
            fs::write(dir.path().join(path), "anchor").unwrap();
        }
        let args = json!({"files":[["a","anchor","A","after"],["b","anchor","B","after"],["c","anchor","C","after"]]});
        let error = call_with(
            &root,
            &args,
            &cancel,
            None,
            |root, path, edits, dry, cancel| {
                if path == "b" {
                    writer::edit_group_with(root, path, edits, dry, cancel, || {
                        let external = dir.path().join("external");
                        fs::write(&external, "external save").unwrap();
                        fs::rename(&external, dir.path().join("b")).unwrap();
                    })
                } else {
                    writer::edit_group(root, path, edits, dry, cancel)
                }
            },
        )
        .err()
        .unwrap();
        assert!(error.contains("completed rows [1, 2] (saved 2)"), "{error}");
        assert!(
            error.contains("committed group rows [2]") && error.contains("not attempted [3]"),
            "{error}"
        );
        assert!(
            error.contains("recovery file retained") && error.contains("verify file"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "anchorA");
        assert_eq!(fs::read_to_string(dir.path().join("b")).unwrap(), "anchorB");
        assert_eq!(fs::read_to_string(dir.path().join("c")).unwrap(), "anchor");
        let backup = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.is_dir())
            .unwrap()
            .join("previous");
        assert_eq!(fs::read_to_string(backup).unwrap(), "external save");
    }

    #[cfg(windows)]
    #[test]
    fn flow_validates_before_writing_and_reads_committed_lines() {
        use crate::{flow, recall::Recall};
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut memory = Recall::default();
        fs::write(dir.path().join("a"), "first\nsecond\n").unwrap();
        fs::write(dir.path().join("b"), "other\n").unwrap();
        let files = json!([
            ["a", "second", "SECOND"],
            ["b", "other", "OTHER"],
            ["a", "first", "FIRST"]
        ]);
        for args in [
            json!({"files":files,"path":"a"}),
            json!({"files":files,"out":"data","then_read":1}),
            json!({"files":[["a","first","FIRST"],["b","","bad"]]}),
            json!({"path":"a","old":"first","new":"FIRST","count":"before"}),
            json!({"path":"a","old":"first","new":"FIRST","count":"1"}),
            json!({"path":"a","edits":[["","FIRST","after"]]}),
            json!({"files":[["a","first","FIRST","unknown"]]}),
            json!({"files":[["a","first","FIRST",0]]}),
        ] {
            assert!(flow::call(&root, "edit", &args, &cancel, &mut memory).is_err());
            assert_eq!(
                fs::read_to_string(dir.path().join("a")).unwrap(),
                "first\nsecond\n"
            );
        }
        let dry = flow::call(
            &root,
            "edit",
            &json!({"files":files,"dry_run":true,"out":"data"}),
            &cancel,
            &mut memory,
        )
        .unwrap();
        let Output::Data(dry) = dry else {
            panic!("expected data")
        };
        assert!(dry["files"][0].get("proposed").is_some());
        assert_eq!(
            fs::read_to_string(dir.path().join("a")).unwrap(),
            "first\nsecond\n"
        );
        let read = flow::call(
            &root,
            "edit",
            &json!({"files":files,"then_read":1}),
            &cancel,
            &mut memory,
        )
        .unwrap();
        let Output::Data(read) = read else {
            panic!("expected data")
        };
        assert_eq!(read["result"], json!({"saved":2,"unchanged":0}));
        assert!(read["read"].as_str().unwrap().contains("FIRST"));
        assert!(read["read"].as_str().unwrap().contains("OTHER"));
        assert!(read["read"].as_str().unwrap().contains("rev="));
        assert_eq!(
            fs::read_to_string(dir.path().join("a")).unwrap(),
            "FIRST\nSECOND\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn inserts_across_files_and_reads_inserted_lines() {
        use crate::{flow, recall::Recall};
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut memory = Recall::default();
        fs::write(dir.path().join("a"), "甲\r\n乙\r\n").unwrap();
        fs::write(dir.path().join("b"), "anchor\n").unwrap();
        let args = json!({"files":[["a","乙","\r\n新增","after"],["b","anchor","前\n","before"]],"then_read":1});
        let output = flow::call(&root, "edit", &args, &cancel, &mut memory).unwrap();
        let Output::Data(data) = output else {
            panic!("expected data")
        };
        assert_eq!(data["result"], json!({"saved":2,"unchanged":0}));
        assert!(data["read"].as_str().unwrap().contains("新增"));
        assert!(data["read"].as_str().unwrap().contains("前"));
        assert_eq!(
            fs::read_to_string(dir.path().join("a")).unwrap(),
            "甲\r\n乙\r\n新增\r\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("b")).unwrap(),
            "前\nanchor\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn compact_read_maps_groups_to_original_rows() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let long = format!("{0}/{0}/{0}/b", "x".repeat(105));
        let target = dir.path().join(&long);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "three").unwrap();
        fs::write(dir.path().join("a"), "one two").unwrap();
        let args = json!({"files":[["a","one","ONE"],["a","two","TWO"],[long,"three","THREE"]],"then_read":1});
        let Output::Data(data) = call(&root, &args, &cancel, Some(1)).unwrap() else {
            panic!("expected data");
        };
        assert_eq!(data["result"]["read_rows"], json!([1, 3]));
        let read = data["read"].as_str().unwrap();
        assert!(read.starts_with("#N refers to original files row read_rows[N-1]"));
        assert!(read.contains("#2 rev=") && read.contains("THREE"));
        assert!(serde_json::to_vec(&data).unwrap().len() <= crate::codec::REPLY_BYTES);
    }

    #[cfg(windows)]
    #[test]
    fn failed_read_maps_group_entries_to_original_rows() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), "A B").unwrap();
        fs::write(dir.path().join("b"), "b").unwrap();
        let args = json!({"files":[["a","A","a"],["a","B","b"],["b","b","Z"],["./b","Z","Q"]],"then_read":1});
        let error = call(&root, &args, &cancel, Some(1)).err().unwrap();
        assert!(
            error.contains("batch completed; subsequent read failed"),
            "{error}"
        );
        assert!(
            error.contains("original files rows [1,3,4]") && error.contains("#2"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "a b");
        assert_eq!(fs::read_to_string(dir.path().join("b")).unwrap(), "Q");
    }

    #[cfg(windows)]
    #[test]
    fn failure_reads_only_completed_files_and_bounds_the_reply() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(
            dir.path().join("a"),
            format!("first\n{}", "文字\n".repeat(8000)),
        )
        .unwrap();
        fs::write(dir.path().join("b"), "second").unwrap();
        fs::write(dir.path().join("c"), "third").unwrap();
        let args = json!({"files":[["a","first","DONE"],["b","missing","bad"],["a","文字","文字",8000],["c","third","NO"]]});
        let error = call(&root, &args, &cancel, Some(8000)).err().unwrap();
        assert!(
            error.starts_with("batch stopped: completed rows [1, 3] (saved 1)"),
            "{error}"
        );
        assert!(error.contains("failed group rows [2]") && error.contains("not attempted [4]"));
        assert!(error.contains("Readback of completed files") && error.contains("DONE"));
        assert!(error.len() <= crate::codec::REPLY_BYTES);
        assert_eq!(fs::read_to_string(dir.path().join("c")).unwrap(), "third");
    }

    #[cfg(windows)]
    #[test]
    fn failure_readback_checks_written_revision_and_skips_on_cancel() {
        use std::{collections::BTreeMap, fs, sync::atomic::Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), "first").unwrap();
        fs::write(dir.path().join("b"), "second").unwrap();
        let args = json!({"files":[["a","first","DONE"],["b","missing","bad"]]});
        let error = call_with(
            &root,
            &args,
            &cancel,
            Some(1),
            |root, path, edits, dry, cancel| {
                if path == "b" {
                    fs::write(dir.path().join("a"), "external save").unwrap();
                }
                writer::edit_group(root, path, edits, dry, cancel)
            },
        )
        .err()
        .unwrap();
        assert!(
            error.contains("saved 1") && error.contains("Completed files readback failed"),
            "{error}"
        );
        assert!(!error.contains("Readback of completed files"));
        assert_eq!(
            fs::read_to_string(dir.path().join("a")).unwrap(),
            "external save"
        );
        fs::write(dir.path().join("a"), "first").unwrap();
        let error = call_with(
            &root,
            &args,
            &cancel,
            Some(1),
            |root, path, edits, dry, cancel| {
                if path == "b" {
                    cancel.store(true, Ordering::Relaxed);
                }
                writer::edit_group(root, path, edits, dry, cancel)
            },
        )
        .err()
        .unwrap();
        assert!(
            error.contains("saved 1") && cancel.load(Ordering::Relaxed),
            "{error}"
        );
        assert!(
            !error.contains("Readback of completed files") && !error.contains("readback failed")
        );
    }

    #[cfg(windows)]
    #[test]
    fn long_failure_keeps_recovery_details_without_reading() {
        use std::{collections::BTreeMap, fs};
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), "first").unwrap();
        let args = json!({"files":[["a","first","DONE"],["b","missing","bad"]]});
        let detail = format!(
            "{} recovery file retained at important-path",
            "x".repeat(12000)
        );
        for then in [None, Some(1)] {
            let error = call_with(
                &root,
                &args,
                &cancel,
                then,
                |root, path, edits, dry, cancel| {
                    if path == "b" {
                        Err(detail.clone())
                    } else {
                        writer::edit_group(root, path, edits, dry, cancel)
                    }
                },
            )
            .err()
            .unwrap();
            assert!(error.contains(&detail));
            assert!(!error.contains("Readback of completed files"));
            fs::write(dir.path().join("a"), "first").unwrap();
        }
    }
}

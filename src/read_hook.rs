//! Conservative recognition of literal local reads. Directory checks inspect metadata only.
use crate::fsroot::{Kind, Root};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn schema() -> Value {
    json!({
        "name":"read_hook",
        "description":"仅供宿主 PreToolUse 使用。",
        "inputSchema":{
            "type":"object",
            "properties":{"command":{"type":"string"},"cwd":{"type":"string"}},
            "required":["command","cwd"],
            "additionalProperties":false
        },
        "annotations":{"readOnlyHint":true,"openWorldHint":false}
    })
}

fn literal_path(path: &str, root: &Root) -> bool {
    let bytes = path.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let tail = if drive_absolute {
        let p = Path::new(path);
        if !cfg!(windows)
            || !p.is_absolute()
            || crate::fsroot::validate(p).is_err()
            || root
                .aliases
                .values()
                .any(|alias| crate::fsroot::same_path(alias, p))
            || !(crate::fsroot::inside(&root.base, p)
                || root
                    .aliases
                    .values()
                    .any(|alias| crate::fsroot::inside(alias, p)))
        {
            return false;
        }
        &path[3..]
    } else {
        if path.starts_with(['/', '\\']) {
            return false;
        }
        path.trim_end_matches(['/', '\\'])
    };
    // Restrict each component to ordinary names, excluding PowerShell syntax,
    // wildcard characters, alternate streams and Windows device names.
    tail.split(['/', '\\']).all(|part| {
        if matches!(part, "." | "..") {
            return !drive_absolute;
        }
        if part.is_empty()
            || part.ends_with([' ', '.'])
            || !part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.'))
        {
            return false;
        }
        crate::fsroot::validate(std::path::Path::new(part)).is_ok()
    })
}

#[derive(Clone, Debug)]
struct Token<'a> {
    text: &'a str,
    quoted: bool,
}

impl Token<'_> {
    fn flag(&self, name: &str) -> bool {
        !self.quoted && self.text.eq_ignore_ascii_case(name)
    }
}

fn tokens(mut input: &str) -> Option<Vec<Token<'_>>> {
    let mut result = Vec::new();
    loop {
        input = input.trim_start_matches([' ', '\t']);
        if input.is_empty() {
            return Some(result);
        }
        let first = input.as_bytes()[0];
        if matches!(first, b'\'' | b'"') {
            let end = input[1..].find(first as char)? + 1;
            let value = &input[1..end];
            if value.contains(['$', '\r', '\n']) || value.contains(char::from(96)) {
                return None;
            }
            input = &input[end + 1..];
            if !input.is_empty() && !input.starts_with([' ', '\t', '|', ',']) {
                return None;
            }
            result.push(Token {
                text: value,
                quoted: true,
            });
        } else if matches!(first, b'|' | b',') {
            result.push(Token {
                text: &input[..1],
                quoted: false,
            });
            input = &input[1..];
        } else {
            let end = input.find([' ', '\t', '|', ',']).unwrap_or(input.len());
            let value = &input[..end];
            if value.contains([
                '\'', '"', '$', '#', '\r', '\n', '>', '<', '&', '(', ')', '{', '}', '@',
            ]) || value.contains(char::from(96))
            {
                return None;
            }
            result.push(Token {
                text: value,
                quoted: false,
            });
            input = &input[end..];
        }
    }
}

fn path_token(t: &Token<'_>, root: &Root) -> bool {
    !t.text.starts_with('-') && literal_path(t.text, root)
}

fn text_document(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".md", ".txt", ".json", ".toml", ".rs", ".py", ".js", ".mjs", ".ts", ".tsx",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn literal_list(t: &[Token<'_>], root: &Root, document: bool) -> Option<(Vec<String>, usize)> {
    let mut paths = Vec::new();
    let mut i = 0;
    loop {
        let p = t.get(i)?;
        if !path_token(p, root)
            || p.text.ends_with(['/', '\\'])
            || document && !text_document(p.text)
        {
            return None;
        }
        paths.push(p.text.replace('\\', "/"));
        i += 1;
        if !t.get(i).is_some_and(|x| x.flag(",")) {
            return Some((paths, i));
        }
        i += 1;
    }
}

fn content_read(t: &[Token<'_>], root: &Root) -> Option<(bool, Option<usize>, Vec<String>)> {
    if !t.first()?.flag("Get-Content") {
        return None;
    }
    let mut rest = &t[1..];
    let mut raw = false;
    let mut head = None;
    let mut paths = None;
    while !rest.is_empty() {
        if rest[0].flag("-Raw") && !raw {
            raw = true;
            rest = &rest[1..];
        } else if ["-TotalCount", "-First", "-Head"]
            .iter()
            .any(|flag| rest[0].flag(flag))
            && head.is_none()
        {
            let n = rest.get(1)?;
            if n.quoted || !n.text.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            // The suggested Code Mode call must preserve the integer exactly.
            let n = n
                .text
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0 && *n as u64 <= 9_007_199_254_740_991)?;
            head = Some(n);
            rest = &rest[2..];
        } else {
            if paths.is_some() {
                return None;
            }
            if rest[0].flag("-LiteralPath") || rest[0].flag("-Path") {
                rest = &rest[1..];
            }
            let (list, used) = literal_list(rest, root, true)?;
            paths = Some(list);
            rest = &rest[used..];
        }
    }
    if raw && head.is_some() {
        return None;
    }
    Some((raw, head, paths?))
}

fn hash_read(t: &[Token<'_>], root: &Root) -> Option<(bool, Vec<String>)> {
    if !t.first()?.flag("Get-FileHash") {
        return None;
    }
    let mut rest = &t[1..];
    let mut algorithm = false;
    let mut paths = None;
    while !rest.is_empty() {
        if rest[0].flag("-Algorithm") && !algorithm {
            if !rest.get(1)?.text.eq_ignore_ascii_case("SHA256") {
                return None;
            }
            algorithm = true;
            rest = &rest[2..];
        } else {
            if paths.is_some() {
                return None;
            }
            if rest[0].flag("-LiteralPath") || rest[0].flag("-Path") {
                rest = &rest[1..];
            }
            let (list, used) = literal_list(rest, root, false)?;
            paths = Some(list);
            rest = &rest[used..];
        }
    }
    Some((!algorithm, paths?))
}

fn directory_read(t: &[Token<'_>], root: &Root) -> Option<(bool, Value)> {
    if !t.first()?.flag("Get-ChildItem") {
        return None;
    }
    let pipe = t.iter().position(|x| x.flag("|"));
    let (args, projection) = match pipe {
        Some(i) => {
            let tail = &t[i + 1..];
            if !tail.first()?.flag("Select-Object") {
                return None;
            }
            let tail = &tail[1..];
            let tail = if tail.first().is_some_and(|x| x.flag("-Property")) {
                &tail[1..]
            } else {
                tail
            };
            let fields = match tail {
                [a] if a.text.eq_ignore_ascii_case("Name") => "name".into(),
                [a, comma, b] if comma.flag(",") => {
                    format!("{},{}", a.text, b.text).to_ascii_lowercase()
                }
                _ => return None,
            };
            if !matches!(fields.as_str(), "name" | "name,length") {
                return None;
            }
            (&t[1..i], fields)
        }
        None => (&t[1..], String::new()),
    };
    let mut force = false;
    let mut kind = None;
    let mut path = None;
    let mut filter = None;
    let mut name_only = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.flag("-Name") && pipe.is_none() && !name_only {
            name_only = true;
        } else if a.flag("-Force") && !force {
            force = true;
        } else if (a.flag("-File") || a.flag("-Directory")) && kind.is_none() {
            kind = Some(if a.flag("-File") { "file" } else { "dir" });
        } else if a.flag("-Filter") && filter.is_none() {
            i += 1;
            let s = args.get(i)?.text.strip_prefix("*.")?;
            if s.is_empty() || !s.bytes().all(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            filter = Some(format!(r"(?i)\.{}$", s));
        } else {
            if path.is_some() {
                return None;
            }
            if a.flag("-LiteralPath") || a.flag("-Path") {
                i += 1;
            }
            let p = args.get(i)?;
            if !path_token(p, root)
                || p.text
                    .split(['/', '\\'])
                    .any(|c| c.eq_ignore_ascii_case(".git"))
            {
                return None;
            }
            path = Some(p.text);
        }
        i += 1;
    }
    if pipe.is_none() && !name_only {
        return None;
    }
    if !force && !cfg!(windows) {
        return None;
    }
    let path = path.unwrap_or(".");
    let mut query = json!({"path":path.replace('\\', "/"),"depth":1,"type":kind.unwrap_or("any"),
        "out":if projection == "name" || name_only { "names" } else { "stat" }});
    if let Some(regex) = filter {
        query["name_regex"] = regex.into();
    }
    Some((force, query))
}

fn supported_directory(path: &str, root: &Root) -> Option<()> {
    // The walker always omits .git. Inspect only this entry, never enumerate.
    let dir = root.resolve(path, Kind::Entry).ok()?;
    if !dir.is_dir()
        || dir
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return None;
    }
    match std::fs::symlink_metadata(dir.join(".git")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(()),
        _ => None,
    }
}

fn supported_files(paths: &[String], root: &Root) -> Option<()> {
    // Resolve only after the entire command has passed the literal syntax checks.
    // Kind::File rejects directories, missing paths and links without reading contents.
    for path in paths {
        let components = path.split('/').collect::<Vec<_>>();
        if matches!(components.last(), Some(&"." | &"..")) {
            return None;
        }
        for (i, part) in components.iter().enumerate() {
            if matches!(*part, "." | "..") && i > 0 {
                let prefix = components[..i].join("/");
                if !root.resolve(&prefix, Kind::Entry).ok()?.is_dir() {
                    return None;
                }
            }
        }
        root.resolve(path, Kind::File).ok()?;
    }
    Some(())
}

fn suggestion(command: &str, root: &Root) -> Option<String> {
    // Most shell commands are unrelated. Avoid tokenizing or inspecting them.
    let first = command
        .trim_start_matches([' ', '\t'])
        .split([' ', '\t'])
        .next()?;
    let kind = if first.eq_ignore_ascii_case("Get-Content") {
        "content"
    } else if first.eq_ignore_ascii_case("Get-FileHash") {
        "hash"
    } else if first.eq_ignore_ascii_case("Get-ChildItem") {
        "directory"
    } else {
        return None;
    };
    if command.contains(['\r', '\n']) {
        return None;
    }
    let parts = command.split(';').map(tokens).collect::<Option<Vec<_>>>()?;
    if parts.is_empty() || parts.iter().any(Vec::is_empty) {
        return None;
    }
    if kind == "content" {
        let reads = parts
            .iter()
            .map(|t| content_read(t, root))
            .collect::<Option<Vec<_>>>()?;
        if reads
            .iter()
            .any(|r| r.0 != reads[0].0 || r.1.is_some() != reads[0].1.is_some())
        {
            return None;
        }
        let paths = reads
            .iter()
            .flat_map(|r| r.2.iter().cloned())
            .collect::<Vec<_>>();
        supported_files(&paths, root)?;
        let files = reads
            .into_iter()
            .flat_map(|(_, head, paths)| {
                paths.into_iter().map(move |path| match head {
                    Some(n) => json!({"path":path,"start":1,"end":n}),
                    None => json!(path),
                })
            })
            .collect::<Vec<_>>();
        let args = json!({"files":files});
        return Some(format!(
            "本次命令未运行。请用 tools.mcp__files__read({args}) 读取分段正文，按 next 续读。需要 PowerShell 原始语义时，可在命令末尾加注释说明用途以放行。"
        ));
    }
    if kind == "hash" {
        let hashes = parts
            .iter()
            .map(|t| hash_read(t, root))
            .collect::<Option<Vec<_>>>()?;
        let default = hashes.iter().any(|r| r.0);
        let paths = hashes.into_iter().flat_map(|r| r.1).collect::<Vec<_>>();
        supported_files(&paths, root)?;
        let args = json!({"files":paths,"out":"sha256"});
        let algorithm = if default {
            "按 PowerShell 默认 SHA256"
        } else {
            "获取 SHA256"
        };
        return Some(format!(
            "本次命令未运行。请用 tools.mcp__files__read({args}) {algorithm}。"
        ));
    }
    // Validate the complete command shape before checking directory metadata.
    if !parts
        .iter()
        .all(|t| t.first().is_some_and(|x| x.flag("Get-ChildItem")))
    {
        return None;
    }
    let queries = parts
        .iter()
        .map(|t| directory_read(t, root))
        .collect::<Option<Vec<_>>>()?;
    let force = queries.first()?.0;
    if queries.iter().any(|q| q.0 != force) {
        return None;
    }
    let queries = queries.into_iter().map(|q| q.1).collect::<Vec<_>>();
    for query in &queries {
        supported_directory(query["path"].as_str()?, root)?;
    }
    let hidden = if force { json!(true) } else { json!("windows") };
    let args = if queries.len() == 1 {
        let mut args = queries[0].clone();
        args["hidden"] = hidden;
        args["no_ignore"] = true.into();
        args
    } else {
        json!({"queries":queries,"hidden":hidden,"no_ignore":true})
    };
    Some(format!(
        "本次命令未运行。请用 tools.mcp__files__find({args})，按 next 续查。names 返回相对名称，目录带 /。stat 的 Name 取 path 末段，Length 对应文件 bytes，目录无 bytes。"
    ))
}

fn same_directory(cwd: &str, base: &Path) -> bool {
    let cwd = Path::new(cwd);
    cwd.is_absolute() && base.is_absolute() && crate::fsroot::same_path(base, cwd)
}

pub(super) fn call(args: &Value, root: &Root) -> String {
    let (Some(command), Some(cwd)) = (
        args.get("command").and_then(Value::as_str),
        args.get("cwd").and_then(Value::as_str),
    ) else {
        return "{}".into();
    };
    if args.as_object().is_none_or(|o| o.len() != 2) {
        return "{}".into();
    }
    let reason = same_directory(cwd, &root.base)
        .then(|| suggestion(command, root))
        .flatten();
    let result = if let Some(reason) = reason {
        json!({"hookSpecificOutput":{
            "hookEventName":"PreToolUse",
            "permissionDecision":"deny",
            "permissionDecisionReason":reason
        }})
    } else {
        json!({})
    };
    result.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_at(base: &Path) -> Root {
        Root {
            base: base.to_owned(),
            read_only: true,
            aliases: Default::default(),
        }
    }

    fn evaluate(command: &str) -> String {
        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        for path in [
            "a.md",
            "a b.md",
            "b.md",
            "one.md",
            "two.md",
            "three.txt",
            "目录/a.TXT",
            "src/a.rs",
            "docs/a b.json",
            "a.bin",
            "b.bin",
            "a.mp4",
            "media/b video.mp4",
            "a.rs",
            "docs/b.json",
            "c.ts",
            "d.ts",
        ] {
            let file = tmp.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, []).unwrap();
        }
        let base = tmp.path();
        call(&json!({"command":command,"cwd":base}), &root_at(base))
    }

    fn reason(result: &str) -> String {
        serde_json::from_str::<Value>(result).unwrap()["hookSpecificOutput"]
            ["permissionDecisionReason"].as_str().unwrap().to_owned()
    }

    fn suggested_args(reason: &str, tool: &str) -> Value {
        let tail = reason.split_once(tool).unwrap().1;
        let args = tail.strip_prefix('(').unwrap();
        serde_json::Deserializer::from_str(args)
            .into_iter::<Value>()
            .next()
            .unwrap()
            .unwrap()
    }

    #[test]
    fn suggests_literal_text_and_sha256() {
        let r = reason(&evaluate(
            r#"Get-Content src/a.rs; Get-Content -LiteralPath 'docs/a b.json'"#,
        ));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["src/a.rs","docs/a b.json"]})
        );
        let r = reason(&evaluate(
            r#"Get-FileHash -Algorithm SHA256 -LiteralPath 'a.bin'; Get-FileHash b.bin -Algorithm SHA256"#,
        ));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["a.bin","b.bin"],"out":"sha256"})
        );
        let r = reason(&evaluate(r#"Get-FileHash .\a.mp4,'media\b video.mp4'"#));
        assert!(r.contains("PowerShell 默认 SHA256"));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["./a.mp4","media/b video.mp4"],"out":"sha256"})
        );
        let r = reason(&evaluate(
            r#"Get-Content -Raw -Path .\a.rs,'docs\b.json'; Get-Content -LiteralPath c.ts, d.ts -Raw"#,
        ));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["./a.rs","docs/b.json","c.ts","d.ts"]})
        );
        for command in [
            "Get-Content a.rs -Encoding utf8",
            "Get-Content a.rs -ErrorAction Stop",
            "Get-Content a.rs; Get-FileHash a.rs -Algorithm SHA256",
            "Get-FileHash a.bin -Algorithm MD5",
            "Get-FileHash a*.bin -Algorithm SHA256",
            "Get-Content a.rs | Select-Object Name",
            "Get-Content $path",
            "Get-Content a.rs; Set-Content b.rs x",
            "Get-Content -Raw a.rs,b.ps1",
            "Get-Content -Path 'a,b.md'",
            "Get-FileHash 'a,b.mp4'",
            "Get-FileHash a.mp4,$other",
            "Get-FileHash a.mp4,*.mp4",
            "Get-FileHash a.mp4 | Select-Object Hash",
            "Get-FileHash a.mp4; .\\script.ps1",
            "Get-FileHash a.mp4 -Algorithm SHA1",
            "Get-FileHash a.mp4,,b.mp4",
            "Get-Content -Raw a.md; Get-Content b.md",
        ] {
            assert_eq!(evaluate(command), "{}", "{command}");
        }
    }

    #[test]
    fn file_metadata_is_required_after_syntax_matches() {
        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let base = tmp.path();
        std::fs::write(base.join("a.md"), b"sample").unwrap();
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::create_dir(base.join("directory.md")).unwrap();
        let root = root_at(base);
        let run = |command: &str| call(&json!({"command":command,"cwd":base}), &root);
        for command in [
            "Get-Content ./a.md",
            "Get-Content -Raw sub/../a.md",
            "Get-FileHash ./a.md",
        ] {
            assert!(run(command).contains("permissionDecision"), "{command}");
        }
        for command in [
            "Get-Content directory.md",
            "Get-Content missing.md",
            "Get-Content a.md,missing.md",
            "Get-Content -Raw a.md; Get-Content -Raw missing.md",
            "Get-FileHash directory.md",
            "Get-FileHash .",
            "Get-FileHash ..",
            "Get-FileHash a.md,missing.md",
            "Get-FileHash missing/../a.md",
            "Get-FileHash a.md/../a.md",
            "Get-FileHash a.md/.",
            "Get-Content -Raw a.md # PowerShell needs a single string",
            "Get-FileHash a.md -Algorithm SHA1",
        ] {
            assert_eq!(run(command), "{}", "{command}");
        }
        let r = reason(&run("Get-Content -Raw a.md"));
        assert!(r.contains("分段正文") && r.contains("注释"));
        assert_eq!(
            call(
                &json!({"command":"Get-Content a.md","cwd":base.join("sub")}),
                &root
            ),
            "{}"
        );

        #[cfg(windows)]
        let link = std::os::windows::fs::symlink_file(base.join("a.md"), base.join("link.md"));
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(base.join("a.md"), base.join("link.md"));
        #[cfg(any(windows, unix))]
        match link {
            Ok(()) => {
                assert_eq!(run("Get-Content link.md"), "{}");
                assert_eq!(run("Get-FileHash a.md,link.md"), "{}");
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(1314) =>
            {
                eprintln!(
                    "Skipping symlink assertions because the test cannot create a symlink: {e}"
                );
            }
            Err(e) => panic!("cannot create test symlink: {e}"),
        }
    }

    #[test]
    fn hash_literal_grammar_does_not_depend_on_existing_files() {
        let root = root_at(&std::env::current_dir().unwrap());
        let parse = |command: &str| tokens(command).and_then(|t| hash_read(&t, &root));
        assert_eq!(
            parse("Get-FileHash a.mp4,b.mp4"),
            Some((true, vec!["a.mp4".into(), "b.mp4".into()]))
        );
        assert_eq!(
            parse("Get-FileHash -Algorithm SHA256 -Path a.mp4"),
            Some((false, vec!["a.mp4".into()]))
        );
        for command in [
            "Get-FileHash a.mp4 -Algorithm SHA1",
            "Get-FileHash 'a,b.mp4'",
            "Get-FileHash a.mp4,$other",
            "Get-FileHash *.mp4",
            "Get-FileHash a.mp4 | Select-Object Hash",
            "Get-FileHash a.mp4 # original output",
        ] {
            assert!(parse(command).is_none(), "{command}");
        }
    }

    #[test]
    fn head_reads_use_line_ranges_and_reject_other_semantics() {
        let r = reason(&evaluate(
            "Get-Content -First 3 a.md,b.md; Get-Content a.md -Head 7",
        ));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":[{"path":"a.md","start":1,"end":3},
                {"path":"b.md","start":1,"end":3},{"path":"a.md","start":1,"end":7}]})
        );
        let r = reason(&evaluate("Get-Content -TotalCount 2 -LiteralPath a.md"));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read")["files"][0]["end"],
            2
        );
        for command in [
            "Get-Content a.md -TotalCount 0",
            "Get-Content a.md -First -1",
            "Get-Content a.md -Head $n",
            "Get-Content a.md -First (1+1)",
            "Get-Content a.md -First '3'",
            "Get-Content a.md -First 2 -Raw",
            "Get-Content a.md -First 2 -Tail 1",
            "Get-Content a.md -First 2 -TotalCount 2",
            "Get-Content a.md -First 2; Get-Content b.md",
            "Get-Content a.md -First 2 | Select-Object Name",
            "Get-Content a.md,missing.md -First 2",
        ] {
            assert_eq!(evaluate(command), "{}", "{command}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn absolute_paths_in_base_match_relative_paths_without_matching_siblings() {
        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let base = tmp.path().join("project");
        let sibling = tmp.path().join("project-other");
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        for name in ["a.md", "b.md"] {
            std::fs::write(base.join(name), []).unwrap();
        }
        std::fs::write(sibling.join("a.md"), []).unwrap();
        let root = root_at(&base);
        let run = |command: &str| call(&json!({"command":command,"cwd":base}), &root);
        let a = base.join("a.md");
        let b = base.join("b.md");
        let a = a.to_str().unwrap();
        let b = b.to_str().unwrap();
        let r = reason(&run(&format!("Get-FileHash '{a}','{b}'")));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":[a.replace('\\', "/"),b.replace('\\', "/")],"out":"sha256"})
        );
        let r = reason(&run("Get-FileHash a.md,b.md"));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["a.md","b.md"],"out":"sha256"})
        );
        let r = reason(&run(&format!("Get-Content -Raw -Path '{a}',b.md")));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":[a.replace('\\', "/"),"b.md"]})
        );
        let r = reason(&run(&format!("Get-Content '{a}','{b}'")));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":[a.replace('\\', "/"),b.replace('\\', "/")]})
        );
        let r = reason(&run("Get-Content a.md,b.md"));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__read"),
            json!({"files":["a.md","b.md"]})
        );
        let other = sibling.join("a.md");
        for command in [
            format!("Get-Content '{}'", other.display()),
            format!("Get-FileHash '{a}','{}'", other.display()),
            format!("Get-Content '{}\\..\\a.md'", base.display()),
            format!("Get-FileHash '{}\\.\\a.md'", base.display()),
            format!("Get-FileHash '\\\\?\\{a}'"),
        ] {
            assert_eq!(run(&command), "{}", "{command}");
        }
    }

    #[test]
    fn directory_suggestions_require_a_real_directory_and_matching_visibility() {
        let base = std::env::current_dir().unwrap();
        let tmp = tempfile::tempdir_in(&base).unwrap();
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let root = root_at(&base);
        let run = |command: &str| call(&json!({"command":command,"cwd":base}), &root);
        let r = reason(&run(&format!(
            "Get-ChildItem -LiteralPath {name} -Force -Name"
        )));
        assert_eq!(
            suggested_args(&r, "tools.mcp__files__find"),
            json!({"path":name,"depth":1,"type":"any","out":"names","hidden":true,"no_ignore":true})
        );
        let r = reason(&run(&format!("Get-ChildItem -Name -Force {name}")));
        assert_eq!(suggested_args(&r, "tools.mcp__files__find")["out"], "names");
        let r = reason(&run(&format!(
            "Get-ChildItem {name} -Force -File -Filter '*.rs' | Select-Object Name,Length; Get-ChildItem {name} -Force -Directory -Name"
        )));
        let args = suggested_args(&r, "tools.mcp__files__find");
        assert_eq!(args["queries"][0]["name_regex"], r"(?i)\.rs$");
        assert_eq!(args["queries"][0]["type"], "file");
        assert_eq!(args["queries"][1]["type"], "dir");
        #[cfg(windows)]
        assert_eq!(
            suggested_args(
                &reason(&run(&format!("Get-ChildItem {name} -Name"))),
                "tools.mcp__files__find"
            )["hidden"],
            "windows"
        );
        #[cfg(not(windows))]
        assert_eq!(run(&format!("Get-ChildItem {name} -Name")), "{}");
        for command in [
            format!("Get-ChildItem {name} -Force -Recurse -Name"),
            format!("Get-ChildItem {name} -Force | Select-Object Na me"),
            format!("Get-ChildItem {name} -Force -Name; Write-Output x"),
            format!("Get-ChildItem {name}/missing -Force -Name"),
            format!("Get-ChildItem {name}/.git -Force -Name"),
            format!("Get-ChildItem {name} -Force | Select-Object 'Name,Length'"),
            format!("Get-ChildItem {name} -Force | Select-Object \"FullName,Length\""),
            format!("Get-ChildItem {name} -Force | Select-Object FullName,Length"),
        ] {
            assert_eq!(run(&command), "{}", "{command}");
        }
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        assert_eq!(run(&format!("Get-ChildItem {name} -Force -Name")), "{}");
    }

    #[test]
    fn implicit_directory_matches_dot_and_still_checks_git() {
        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let base = tmp.path();
        std::fs::write(base.join("a.txt"), []).unwrap();
        let root = root_at(base);
        let run = |command: &str| call(&json!({"command":command,"cwd":base}), &root);
        assert_eq!(
            run("Get-ChildItem -Force -Name"),
            run("Get-ChildItem . -Force -Name")
        );
        assert_eq!(
            run("Get-ChildItem -Force | Select-Object Name,Length"),
            run("Get-ChildItem . -Force | Select-Object Name,Length")
        );
        let args = suggested_args(
            &reason(&run("Get-ChildItem -Force -Name")),
            "tools.mcp__files__find",
        );
        assert_eq!(args["path"], ".");
        #[cfg(windows)]
        {
            let result = run("Get-ChildItem -Name");
            assert_eq!(result, run("Get-ChildItem . -Name"));
            assert_eq!(
                suggested_args(&reason(&result), "tools.mcp__files__find")["hidden"],
                "windows"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(run("Get-ChildItem -Name"), "{}");
        for command in [
            "Get-ChildItem -Force",
            "Get-ChildItem -Force -Path",
            "Get-ChildItem -Force -Name; Write-Output x",
        ] {
            assert_eq!(run(command), "{}", "{command}");
        }
        std::fs::create_dir(base.join(".git")).unwrap();
        assert_eq!(run("Get-ChildItem -Force -Name"), "{}");
        assert_eq!(run("Get-ChildItem -Name"), "{}");
        assert_eq!(
            run("Get-ChildItem -Force | Select-Object Name,Length"),
            "{}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_directory_visibility_is_consistent_across_queries() {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;

        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let base = tmp.path();
        let dir = base.join("sub");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(".ordinary"), []).unwrap();
        for (name, attr) in [("hidden.txt", 2u32), ("system.txt", 4u32)] {
            let path = dir.join(name);
            std::fs::write(&path, []).unwrap();
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: wide is a live, NUL-terminated path.
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attr) }, 0);
            assert_ne!(std::fs::metadata(path).unwrap().file_attributes() & attr, 0);
        }
        let root = root_at(base);
        let run = |command: &str| call(&json!({"command":command,"cwd":base}), &root);
        let r = reason(&run(
            "Get-ChildItem sub -Name; Get-ChildItem sub | Select-Object Name,Length",
        ));
        let args = suggested_args(&r, "tools.mcp__files__find");
        assert_eq!(args["hidden"], "windows");
        assert_eq!(args["no_ignore"], true);
        assert_eq!(args["queries"][0]["out"], "names");
        assert_eq!(args["queries"][1]["out"], "stat");
        let r = reason(&run("Get-ChildItem sub -Force -Name"));
        assert_eq!(suggested_args(&r, "tools.mcp__files__find")["hidden"], true);
        let r = reason(&run("Get-ChildItem sub -File -Filter '*.txt' -Name"));
        let args = suggested_args(&r, "tools.mcp__files__find");
        assert_eq!(args["hidden"], "windows");
        assert_eq!(args["type"], "file");
        assert_eq!(args["name_regex"], r"(?i)\.txt$");
        let r = reason(&run("Get-ChildItem sub | Select-Object Name,Length"));
        assert_eq!(suggested_args(&r, "tools.mcp__files__find")["out"], "stat");
        for command in [
            "Get-ChildItem sub -Name; Get-ChildItem sub -Force -Name",
            "Get-ChildItem sub -Recurse -Name",
            "Get-ChildItem sub | Select-Object FullName,Length",
            "Get-ChildItem sub | Select-Object 'Name,Length'",
        ] {
            assert_eq!(run(command), "{}", "{command}");
        }
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert_eq!(run("Get-ChildItem sub -Name"), "{}");
    }

    #[test]
    fn recognizes_only_complete_literal_reads() {
        for command in [
            "Get-Content -Raw 'a.md'",
            "get-content -RAW -literalpath \"目录\\a.TXT\"",
            "Get-Content -LiteralPath 'a b.md' -Raw",
            "Get-Content -Raw -Path 'a.md'",
            "Get-Content -Raw 'one.md'; Get-Content -Raw 'two.md'; Get-Content -Raw 'three.txt'",
        ] {
            let result: Value = serde_json::from_str(&evaluate(command)).unwrap();
            assert_eq!(
                result["hookSpecificOutput"]["permissionDecision"], "deny",
                "{command}"
            );
            assert_eq!(result["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        }
    }

    #[test]
    fn any_other_operation_leaves_the_whole_command_alone() {
        for command in [
            "Get-Content -Raw 'a.md'; Get-Content 'b.md'",
            "Get-Content -Raw 'a.md'; Write-Output 'x'",
            "Get-Content -Raw 'a.md' > out.txt",
            "Get-Content -Raw 'a.md' | Select-String x",
            "Get-Content -Raw \"$name.md\"",
            "Get-Content -Raw 'a*.md'",
            "Get-Content -Raw 'a.md' # note",
            "Get-Content -Raw 'a.md'\nGet-Content -Raw 'b.md'",
            "Get-Content -Raw -Path '*.md'",
            "Get-Content -Raw 'HKLM:\\a.md'",
            "Get-Content -Raw '\\\\server\\a.md'",
            "Get-Content -Raw 'C:\\docs\\a.md'",
            "Get-Content -Raw 'NUL.txt'",
            "Get-Content -Raw 'COM¹.txt'",
            "Get-Content -Raw 'a.ps1'",
            "tools.mcp__files__read({files:['a.md']})",
            "tools.mcp__files__read_hook({command:\"Get-Content -Raw 'a.md'\"})",
            "",
        ] {
            assert_eq!(evaluate(command), "{}", "{command}");
        }
    }

    #[test]
    fn requires_matching_working_directory_and_exact_arguments() {
        let base = std::env::current_dir().unwrap();
        let command = "Get-Content -Raw 'a.md'";
        for args in [
            json!({"command":command}),
            json!({"command":1,"cwd":base}),
            json!({"command":command,"cwd":1}),
            json!({"command":command,"cwd":"relative"}),
            json!({"command":command,"cwd":base.join("different")}),
            json!({"command":command,"cwd":base,"extra":true}),
            json!({"command":"Get-Content -Raw 'C:\\docs\\a.md'","cwd":base.join("different")}),
            json!(null),
        ] {
            assert_eq!(call(&args, &root_at(&base)), "{}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn compares_normal_windows_separators_and_case() {
        assert!(same_directory(
            "C:/Docs/Project",
            Path::new(r"c:\docs\project")
        ));
        assert!(!same_directory(
            "C:/Docs/Other",
            Path::new(r"c:\docs\project")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn registered_absolute_documents_only() {
        let tmp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let base = tmp.path().join("project");
        let skills = tmp.path().join("skills");
        let other = tmp.path().join("skills-other");
        std::fs::create_dir_all(skills.join("sub")).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&other).unwrap();
        for path in [
            base.join("a.md"),
            skills.join("a.md"),
            skills.join("b.md"),
            skills.join("sub/b.TXT"),
            other.join("a.md"),
        ] {
            std::fs::write(path, []).unwrap();
        }
        let mut root = root_at(&base);
        root.aliases.insert("skills".into(), skills.clone());
        let run = |command: &str, cwd: &Path| call(&json!({"command":command,"cwd":cwd}), &root);
        for command in [
            format!("Get-Content -Raw '{}'", skills.join("a.md").display()),
            format!(
                "Get-Content -LiteralPath '{}' -Raw",
                skills.join("sub/b.TXT").display()
            ),
            format!(
                "Get-Content -Raw a.md; Get-Content -Raw -LiteralPath '{}'",
                skills.join("b.md").display()
            ),
        ] {
            assert!(
                run(&command, &base).contains("permissionDecision"),
                "{command}"
            );
        }
        let other_path = other.join("a.md");
        assert_eq!(
            run(
                &format!("Get-Content -Raw '{}'", other_path.display()),
                &base
            ),
            "{}"
        );
        assert_eq!(
            run(
                &format!("Get-Content -Raw '{}'", skills.join("a.md").display()),
                &other
            ),
            "{}"
        );
        for path in [
            format!("{}\\..\\skills-other\\a.md", skills.display()),
            format!("{}\\NUL.md", skills.display()),
            format!("{}\\*.md", skills.display()),
            r"\\server\shared\skills\a.md".into(),
            skills.display().to_string(),
        ] {
            assert!(!literal_path(&path, &root), "{path}");
        }
        let nested = skills.join("b.md");
        root.aliases.insert("nested_root".into(), nested.clone());
        assert!(!literal_path(nested.to_str().unwrap(), &root));
    }
}

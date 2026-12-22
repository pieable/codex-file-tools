//! Stdio MCP transport. One blocking reader observes cancellation while the
//! calling thread executes tools and writes replies.
use crate::fsroot::Root;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

#[path = "read_hook.rs"]
mod read_hook;

const VERSION: &str = "2026-07-28";
const PREFIX: &str = "io.modelcontextprotocol/";
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_PENDING_BYTES: usize = 48 * 1024 * 1024;
const MAX_PENDING: usize = 512;
const MAX_OUTPUT_MESSAGES: usize = 2048;
const MAX_JSON_DEPTH: usize = 64;
const MAX_JSON_STRUCTURE: usize = 16_384;
const INFO_NAME: &str = "codex-files";

struct Options {
    root: PathBuf,
    aliases: BTreeMap<String, PathBuf>,
    read_only: bool,
    read_hook: bool,
}

fn alias_valid(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn options(args: impl IntoIterator<Item = String>) -> Result<Option<Options>, String> {
    let mut args = args.into_iter();
    let mut root = None;
    let mut aliases = BTreeMap::new();
    let mut read_only = false;
    let mut read_hook = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "codex-files [--root PATH] [--read-root ALIAS=ABS] [--read-only] [--read-hook]\n\
                     Local file tools over stdio. --root sets the base for relative paths, not a sandbox.\n\
                     Absolute paths and parent directories are supported. Use --read-only to disable changes.\n\
                     Use --read-hook to expose the text check for host PreToolUse.\n\
                     Repeat --read-root for read-only aliases, e.g. --read-root skills=C:\\Skills\n\
                     --version prints the version."
                );
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("codex-files {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--root" => {
                if root.is_some() {
                    return Err("duplicate --root".into());
                }
                let p = args
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or("--root requires a path")?;
                root = Some(PathBuf::from(p));
            }
            "--read-only" => read_only = true,
            "--read-hook" => read_hook = true,
            "--read-root" => {
                let item = args.next().ok_or("--read-root requires ALIAS=ABS")?;
                let (alias, path) = item
                    .split_once('=')
                    .ok_or("--read-root requires ALIAS=ABS")?;
                let path = PathBuf::from(path);
                if !alias_valid(alias) || !path.is_absolute() || aliases.contains_key(alias) {
                    return Err(
                        "--read-root requires a unique lowercase alias and an absolute path".into(),
                    );
                }
                aliases.insert(alias.to_owned(), path);
            }
            _ => return Err("Unknown option; use --help".into()),
        }
    }
    let root = match root {
        Some(p) => p,
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    Ok(Some(Options {
        root,
        aliases,
        read_only,
        read_hook,
    }))
}

fn instructions(root: &Root) -> String {
    let mut text = "本地查询优先用 Files。read 合读文件、查 JSON、属性和 SHA256。find 列目录，路径记不全时用 fuzzy。grep 用数组合搜多词，用 definitions 找声明候选，用 context 带回上下文。git 合查状态、增删行数和提交。".to_owned();
    if !root.read_only {
        text.push_str("edit 可校验匹配次数，write 支持新建和按版本覆盖。");
    }
    if !root.aliases.is_empty() {
        text.push_str("只读别名 ");
        text.push_str(
            &root
                .aliases
                .keys()
                .map(|s| format!("@{s}/"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        text.push('。');
    }
    text
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) if s.len() <= 256 => Some(id.to_string()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(id.to_string()),
        _ => None,
    }
}

/// Normal reads and searches paginate before reaching this point. Keep a
/// separate last-resort bound for exceptional diagnostics (e.g. recovery paths).
/// The beginning and end carry commit status and recovery information.
fn tool_reply(result: Result<String, String>) -> Value {
    use crate::codec::REPLY_BYTES;
    let (mut text, failed) = match result {
        Ok(value) => (value, false),
        Err(value) => (value, true),
    };
    if text.len() > REPLY_BYTES {
        const SKIP: &str = "\n[message shortened; do not reuse a partial path]\n";
        let keep = REPLY_BYTES - SKIP.len();
        let start = text.floor_char_boundary(keep / 2);
        let end = text.ceil_char_boundary(text.len() - (keep - start));
        text.replace_range(start..end, SKIP);
    }
    let mut result = json!({"content":[{"type":"text","text":text}]});
    if failed {
        result["isError"] = json!(true);
    }
    result
}

fn flow_reply(result: Result<crate::flow::Output, String>) -> Value {
    use crate::flow::Output;
    match result {
        Ok(Output::Text(text)) => tool_reply(Ok(text)),
        Err(error) => tool_reply(Err(error)),
        Ok(Output::Data(data)) => {
            let text = data.to_string();
            if text.len() > crate::codec::REPLY_BYTES {
                return tool_reply(Err("Structured result exceeds the response limit. Narrow the request with fewer files, a smaller limit or budget.".into()));
            }
            let mut reply = json!({"content":[{"type":"text","text":text}]});
            reply["structuredContent"] = data;
            reply
        }
    }
}

#[cfg(test)]
fn reply(root: &Root, m: &Value, cancel: &AtomicBool) -> Value {
    reply_with_memory(
        root,
        m,
        cancel,
        &mut crate::recall::Recall::default(),
        false,
    )
}

fn reply_with_memory(
    root: &Root,
    m: &Value,
    cancel: &AtomicBool,
    memory: &mut crate::recall::Recall,
    read_hook: bool,
) -> Value {
    let id = m["id"].clone();
    let method = m["method"].as_str().unwrap_or("");
    let empty = json!({});
    let p = match m.get("params") {
        None => &empty,
        Some(p) if p.is_object() => p,
        _ => return rpc_error(id, -32602, "Expected object params"),
    };
    let meta = match p.get("_meta") {
        None => &empty,
        Some(m) if m.is_object() => m,
        _ => return rpc_error(id, -32602, "Invalid metadata"),
    };
    let mk = |key: &str| format!("{PREFIX}{key}");
    let modern = method == "server/discover"
        || (method != "initialize"
            && ["protocolVersion", "clientInfo", "clientCapabilities"]
                .iter()
                .any(|k| meta.get(mk(k)).is_some()));
    if modern {
        let Some(v) = meta.get(mk("protocolVersion")).and_then(Value::as_str) else {
            return rpc_error(id, -32602, "Missing protocol version");
        };
        if v.len() != 10 || !v.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return rpc_error(id, -32602, "Invalid protocol version");
        }
        if v != VERSION {
            return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32022,"message":"Unsupported protocol version",
                "data":{"supported":[VERSION],"requested":v}}});
        }
        if !meta
            .get(mk("clientCapabilities"))
            .is_some_and(Value::is_object)
        {
            return rpc_error(id, -32602, "Missing client capabilities");
        }
        if let Some(info) = meta.get(mk("clientInfo"))
            && (info.get("name").and_then(Value::as_str).is_none()
                || info.get("version").and_then(Value::as_str).is_none())
        {
            return rpc_error(id, -32602, "Invalid client info");
        }
    }
    let mut result = match method {
        "server/discover" => {
            json!({"supportedVersions":[VERSION],"capabilities":{"tools":{}},"instructions":instructions(root)})
        }
        "initialize" => {
            let Some(v) = p.get("protocolVersion").and_then(Value::as_str) else {
                return rpc_error(id, -32602, "Missing protocolVersion");
            };
            let v = if LEGACY.contains(&v) { v } else { LEGACY[0] };
            json!({"protocolVersion":v,"capabilities":{"tools":{}},"serverInfo":{"name":INFO_NAME,"version":env!("CARGO_PKG_VERSION")},"instructions":instructions(root)})
        }
        "ping" => json!({}),
        "tools/list" => {
            if p.get("cursor").is_some() {
                return rpc_error(id, -32602, "Invalid cursor");
            }
            let tools: Value = serde_json::from_str(include_str!("tools.json"))
                .expect("valid embedded tool schemas");
            let mut tools: Vec<Value> = tools
                .as_array()
                .expect("tool array")
                .iter()
                .filter(|t| {
                    !root.read_only || !matches!(t["name"].as_str(), Some("edit" | "write"))
                })
                .cloned()
                .collect();
            if let Some(find) = tools.iter_mut().find(|tool| tool["name"] == "find") {
                let properties = &mut find["inputSchema"]["properties"];
                let mut query_properties = properties.as_object().expect("find properties").clone();
                for key in ["queries", "hidden", "no_ignore", "then_read"] {
                    query_properties.remove(key);
                }
                for property in query_properties.values_mut() {
                    property
                        .as_object_mut()
                        .expect("find property")
                        .remove("description");
                }
                query_properties["out"]["enum"]
                    .as_array_mut()
                    .expect("find output enum")
                    .retain(|value| value != "ref");
                properties["queries"]["items"]["properties"] = Value::Object(query_properties);
            }
            if read_hook {
                tools.push(read_hook::schema());
            }
            json!({"tools":tools})
        }
        "tools/call" => {
            let name = match p.get("name").and_then(Value::as_str) {
                Some(name @ ("read" | "find" | "grep" | "git")) => name,
                Some(name @ ("edit" | "write")) if !root.read_only => name,
                Some("read_hook") if read_hook => "read_hook",
                _ => return rpc_error(id, -32602, "Unknown or unavailable tool"),
            };
            let empty = json!({});
            let args = p.get("arguments").unwrap_or(&empty);
            if name == "read_hook" {
                tool_reply(Ok(read_hook::call(args, root)))
            } else {
                if !args.is_object() {
                    return rpc_error(id, -32602, "Expected object arguments");
                }
                if name == "git" {
                    flow_reply(
                        crate::git_read::call(root, args, cancel).map(crate::flow::Output::Data),
                    )
                } else {
                    flow_reply(crate::flow::call(root, name, args, cancel, memory))
                }
            }
        }
        _ => return rpc_error(id, -32601, "Method not found"),
    };
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({(format!("{PREFIX}serverInfo")):{"name":INFO_NAME,"version":env!("CARGO_PKG_VERSION")}});
        if matches!(method, "server/discover" | "tools/list") {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
    }
    let mut response = json!({"jsonrpc":"2.0","id":id});
    response["result"] = result;
    response
}

struct State {
    stop: AtomicBool,
    // Includes requests currently executing, so cancellation reaches both.
    requests: Mutex<HashMap<String, (Arc<AtomicBool>, usize)>>,
    pending_bytes: std::sync::atomic::AtomicUsize,
    output_bytes: std::sync::atomic::AtomicUsize,
    output_messages: std::sync::atomic::AtomicUsize,
}

impl State {
    fn enqueue(&self, out: &mpsc::Sender<Vec<u8>>, response: Value) -> bool {
        const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
        let Ok(mut data) = serde_json::to_vec(&response) else {
            return false;
        };
        data.push(b'\n');
        let len = data.len();
        if self
            .output_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(len)
                    .filter(|&total| total <= MAX_OUTPUT_BYTES)
            })
            .is_err()
        {
            return false;
        }
        if self
            .output_messages
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_OUTPUT_MESSAGES).then_some(n + 1)
            })
            .is_err()
        {
            self.output_bytes.fetch_sub(len, Ordering::AcqRel);
            return false;
        }
        if out.send(data).is_err() {
            self.output_bytes.fetch_sub(len, Ordering::AcqRel);
            self.output_messages.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    fn remove(&self, key: &str) {
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, bytes)) = requests.remove(key) {
            self.pending_bytes.fetch_sub(bytes, Ordering::AcqRel);
        }
    }

    fn stop(&self) {
        let requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        self.stop.store(true, Ordering::Release);
        for (cancel, _) in requests.values() {
            cancel.store(true, Ordering::Release);
        }
    }
}

enum Work {
    Request(Value, String, Arc<AtomicBool>),
    Stop,
}

// Bound allocation before constructing a Value. Structural characters inside
// JSON strings, including escaped quotes and backslashes, do not count.
fn json_budget(bytes: &[u8]) -> Option<usize> {
    let (mut quoted, mut escaped, mut depth, mut structure) = (false, false, 0usize, 0usize);
    for &b in bytes {
        if quoted {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                quoted = false;
            }
        } else {
            match b {
                b'"' => quoted = true,
                b'{' | b'[' => {
                    depth += 1;
                    structure += 1;
                    if depth > MAX_JSON_DEPTH {
                        return None;
                    }
                }
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                }
                b',' | b':' => structure += 1,
                _ => {}
            }
            if structure > MAX_JSON_STRUCTURE {
                return None;
            }
        }
    }
    // Account for decoded strings, Value nodes, map entries and request metadata.
    Some(
        bytes
            .len()
            .saturating_mul(2)
            .saturating_add(structure.saturating_mul(96))
            .saturating_add(1024),
    )
}

// Returns None at EOF. Oversized frames are discarded through the next newline.
fn frame(reader: &mut impl BufRead) -> io::Result<Option<(Vec<u8>, bool)>> {
    let mut data = Vec::new();
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        let newline = buf.iter().position(|&b| b == b'\n');
        let n = newline.unwrap_or(buf.len());
        if !oversized {
            if data.len() + n > MAX_FRAME {
                data.clear();
                oversized = true;
            } else {
                data.extend_from_slice(&buf[..n]);
            }
        }
        reader.consume(n + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some((data, oversized)));
        }
    }
}

fn receive(state: Arc<State>, tx: mpsc::Sender<Work>, out: mpsc::Sender<Vec<u8>>) {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let send_error = |id, code, message| state.enqueue(&out, rpc_error(id, code, message));
    while !state.stop.load(Ordering::Acquire) {
        let (bytes, oversized) = match frame(&mut input) {
            Ok(Some(f)) => f,
            _ => break,
        };
        let cost = json_budget(&bytes);
        if oversized || cost.is_none() {
            if !send_error(Value::Null, -32700, "Message exceeds JSON limits") {
                break;
            }
            continue;
        }
        let cost = cost.unwrap();
        if crate::extract::has_reserved_key(&bytes) {
            if !send_error(Value::Null, -32600, "Reserved JSON object key") {
                break;
            }
            continue;
        }
        let m: Value = match serde_json::from_slice(&bytes) {
            Ok(m) => m,
            Err(_) => {
                if !send_error(Value::Null, -32700, "Parse error") {
                    break;
                }
                continue;
            }
        };
        if m.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || m.get("method").and_then(Value::as_str).is_none()
        {
            if !send_error(Value::Null, -32600, "Invalid request") {
                break;
            }
            continue;
        }
        if m.get("id").is_none() {
            if m["method"] == "notifications/cancelled"
                && let Some(key) = m
                    .get("params")
                    .and_then(|p| p.get("requestId"))
                    .and_then(id_key)
                && let Some((cancel, _)) = state
                    .requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
            {
                cancel.store(true, Ordering::Release);
            }
            continue;
        }
        let Some(key) = id_key(&m["id"]) else {
            if !send_error(Value::Null, -32600, "Invalid request id") {
                break;
            }
            continue;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let failure = {
            let mut requests = state.requests.lock().unwrap_or_else(|e| e.into_inner());
            if state.stop.load(Ordering::Acquire) {
                break;
            }
            if requests.contains_key(&key) {
                Some((-32600, "Duplicate request id"))
            } else if requests.len() >= MAX_PENDING
                || state
                    .pending_bytes
                    .load(Ordering::Acquire)
                    .saturating_add(cost)
                    > MAX_PENDING_BYTES
            {
                Some((-32000, "Too many pending requests or bytes"))
            } else {
                requests.insert(key.clone(), (cancel.clone(), cost));
                state.pending_bytes.fetch_add(cost, Ordering::AcqRel);
                None
            }
        };
        if let Some((code, message)) = failure {
            if !send_error(m["id"].clone(), code, message) {
                break;
            }
            continue;
        }
        let id = m["id"].clone();
        if tx.send(Work::Request(m, key.clone(), cancel)).is_err() {
            state.remove(&key);
            if !send_error(id, -32000, "Too many pending requests") {
                break;
            }
        }
    }
    state.stop();
    let _ = tx.send(Work::Stop);
}

// Cancel blocking pipe I/O during shutdown. Retrying closes the race where
// cancellation arrives immediately before a thread enters its next syscall.
#[cfg(windows)]
fn finish_threads(reader: thread::JoinHandle<()>, writer: thread::JoinHandle<()>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::CancelSynchronousIo;
    while !reader.is_finished() || !writer.is_finished() {
        // SAFETY: both raw handles belong to live JoinHandles and remain valid
        // until joined below. Cancellation does not close either handle.
        unsafe {
            if !reader.is_finished() {
                CancelSynchronousIo(reader.as_raw_handle() as _);
            }
            if !writer.is_finished() {
                CancelSynchronousIo(writer.as_raw_handle() as _);
            }
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    let _ = reader.join();
    let _ = writer.join();
}

#[cfg(not(windows))]
fn finish_threads(reader: thread::JoinHandle<()>, writer: thread::JoinHandle<()>) {
    if reader.is_finished() {
        let _ = reader.join();
    }
    if writer.is_finished() {
        let _ = writer.join();
    }
}

pub fn run() -> Result<(), String> {
    let args = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| "Invalid command-line encoding"))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(opts) = options(args)? else {
        return Ok(());
    };
    let root = Root::new(&opts.root, opts.read_only, opts.aliases)?;
    serve(root, opts.read_hook);
    Ok(())
}

fn serve(root: Root, read_hook: bool) {
    let mut memory = crate::recall::Recall::default();
    let state = Arc::new(State {
        stop: AtomicBool::new(false),
        requests: Mutex::new(HashMap::new()),
        pending_bytes: std::sync::atomic::AtomicUsize::new(0),
        output_bytes: std::sync::atomic::AtomicUsize::new(0),
        output_messages: std::sync::atomic::AtomicUsize::new(0),
    });
    // Channels allocate lazily. Admission is bounded by the counters in State.
    let (tx, rx) = mpsc::channel();
    let (out, outgoing) = mpsc::channel::<Vec<u8>>();
    let reader_state = Arc::clone(&state);
    let reader_out = out.clone();
    let reader_tx = tx.clone();
    let reader = thread::spawn(move || receive(reader_state, reader_tx, reader_out));
    let writer_state = Arc::clone(&state);
    let writer_tx = tx.clone();
    let writer = thread::spawn(move || {
        let stdout = io::stdout();
        let mut output = stdout.lock();
        while let Ok(data) = outgoing.recv() {
            if writer_state.stop.load(Ordering::Acquire) {
                break;
            }
            let result = output.write_all(&data).and_then(|_| output.flush());
            writer_state
                .output_bytes
                .fetch_sub(data.len(), Ordering::AcqRel);
            writer_state.output_messages.fetch_sub(1, Ordering::AcqRel);
            if result.is_err() {
                break;
            }
        }
        writer_state.stop();
        let _ = writer_tx.send(Work::Stop);
    });
    drop(tx);
    while let Ok(work) = rx.recv() {
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let Work::Request(m, key, cancel) = work else {
            break;
        };
        if !cancel.load(Ordering::Acquire) {
            let response = reply_with_memory(&root, &m, &cancel, &mut memory, read_hook);
            if !cancel.load(Ordering::Acquire)
                && !state.stop.load(Ordering::Acquire)
                && !state.enqueue(&out, response)
            {
                state.stop();
                break;
            }
        }
        state.remove(&key);
    }
    state.stop();
    drop(out);
    finish_threads(reader, writer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Cursor};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    fn root(dir: &std::path::Path, read_only: bool) -> Root {
        Root::new(dir, read_only, BTreeMap::new()).unwrap()
    }

    fn modern(method: &str, params: Value) -> Value {
        let mut params = params;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name":"test","version":"1"}
        });
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
    }

    #[test]
    fn read_hook_is_opt_in_in_both_modes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "test").unwrap();
        let cancel = AtomicBool::new(false);
        for read_only in [false, true] {
            let root = root(dir.path(), read_only);
            for enabled in [false, true] {
                let mut memory = crate::recall::Recall::default();
                let list = reply_with_memory(
                    &root,
                    &modern("tools/list", json!({})),
                    &cancel,
                    &mut memory,
                    enabled,
                );
                let tools = list["result"]["tools"].as_array().unwrap();
                assert_eq!(tools.iter().any(|t| t["name"] == "read_hook"), enabled);
                assert_eq!(
                    tools.len(),
                    (if read_only { 4 } else { 6 }) + usize::from(enabled)
                );
                let call = modern(
                    "tools/call",
                    json!({
                    "name":"read_hook","arguments":{"command":"Get-Content -Raw 'a.md'","cwd":root.base}
                    }),
                );
                let reply = reply_with_memory(&root, &call, &cancel, &mut memory, enabled);
                if enabled {
                    let content = reply["result"]["content"].as_array().unwrap();
                    assert_eq!(content.len(), 1);
                    let result: Value =
                        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
                    assert_eq!(result["hookSpecificOutput"]["permissionDecision"], "deny");
                    let missing = modern(
                        "tools/call",
                        json!({"name":"read_hook","arguments":{
                            "command":"Get-Content -Raw 'missing.md'","cwd":root.base
                        }}),
                    );
                    let reply = reply_with_memory(&root, &missing, &cancel, &mut memory, enabled);
                    let result: Value = serde_json::from_str(
                        reply["result"]["content"][0]["text"].as_str().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(result, json!({}));
                } else {
                    assert_eq!(reply["error"]["code"], -32602);
                }
            }
        }
        assert!(!options(Vec::<String>::new()).unwrap().unwrap().read_hook);
        assert!(
            options(["--read-hook".to_owned()])
                .unwrap()
                .unwrap()
                .read_hook
        );
    }

    #[test]
    fn oversized_diagnostics_preserve_status_and_valid_utf8() {
        let message = format!(
            "write committed {} recovery retained",
            "中文🧭".repeat(5000)
        );
        for failed in [true, false] {
            let response = tool_reply(if failed {
                Err(message.clone())
            } else {
                Ok(message.clone())
            });
            assert_eq!(response["isError"].as_bool().unwrap_or(false), failed);
            let text = response["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= crate::codec::REPLY_BYTES);
            assert!(text.starts_with("write committed") && text.ends_with("recovery retained"));
            assert!(text.contains("message shortened"));
        }
    }

    #[test]
    fn discovery_and_read_only_listing() {
        let dir = tempfile::tempdir().unwrap();
        let aliases = BTreeMap::from([("skills".to_owned(), dir.path().to_owned())]);
        let root = Root::new(dir.path(), true, aliases).unwrap();
        let cancel = AtomicBool::new(false);
        let discovery = reply(&root, &modern("server/discover", json!({})), &cancel);
        let result = &discovery["result"];
        assert_eq!(result["supportedVersions"], json!([VERSION]));
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(result["ttlMs"], 0);
        let init = json!({"jsonrpc":"2.0","id":7,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{}}});
        let initialized = reply(&root, &init, &cancel);
        assert_eq!(
            initialized["result"]["instructions"],
            result["instructions"]
        );
        let instructions = result["instructions"].as_str().unwrap();
        assert!(instructions.contains("@skills/"));
        assert!(
            instructions.contains("read")
                && instructions.contains("find")
                && instructions.contains("grep")
                && instructions.contains("git")
        );
        assert!(!instructions.contains("edit") && !instructions.contains("write"));
        assert!(!instructions.contains(&dir.path().display().to_string()));
        let list = reply(&root, &modern("tools/list", json!({})), &cancel);
        let names: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read", "find", "grep", "git"]);
        for tool in list["result"]["tools"].as_array().unwrap() {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["openWorldHint"], false);
        }
        assert_find_query_schema(&list);
        let writable = Root::new(
            dir.path(),
            false,
            BTreeMap::from([("skills".to_owned(), dir.path().to_owned())]),
        )
        .unwrap();
        let discovery = reply(&writable, &modern("server/discover", json!({})), &cancel);
        let initialized = reply(&writable, &init, &cancel);
        let instructions = discovery["result"]["instructions"].as_str().unwrap();
        assert_eq!(
            initialized["result"]["instructions"],
            discovery["result"]["instructions"]
        );
        assert!(instructions.contains("@skills/"));
        assert!(!instructions.contains(&dir.path().display().to_string()));
        let list = reply(&writable, &modern("tools/list", json!({})), &cancel);
        let tools = list["result"]["tools"].as_array().unwrap();
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert!(instructions.contains(name), "missing tool hint: {name}");
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
        let properties = |name: &str| {
            &tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"]["properties"]
        };
        for (tool, fields) in [
            ("read", &["files", "query", "out"][..]),
            ("find", &["queries", "sort", "group_by", "fuzzy"][..]),
            (
                "grep",
                &["paths", "max_per_file", "then_read", "definitions"][..],
            ),
            ("git", &["status", "diff", "log"][..]),
            ("edit", &["edits", "files", "then_read"][..]),
            ("write", &["path", "rev"][..]),
        ] {
            for field in fields {
                assert!(properties(tool).get(field).is_some(), "{tool}.{field}");
            }
        }
        assert_eq!(
            properties("read")["query"]["properties"]["entries"]["type"],
            "boolean"
        );
        let list = reply(&writable, &modern("tools/list", json!({})), &cancel);
        assert_find_query_schema(&list);
        for tool in list["result"]["tools"].as_array().unwrap() {
            let read = matches!(
                tool["name"].as_str(),
                Some("read" | "find" | "grep" | "git")
            );
            assert_eq!(tool["annotations"]["readOnlyHint"], read);
            assert_eq!(tool["annotations"]["openWorldHint"], false);
        }
        let write = reply(
            &root,
            &modern(
                "tools/call",
                json!({"name":"write",
            "arguments":{"path":"x","text":"bad"}}),
            ),
            &cancel,
        );
        assert_eq!(write["error"]["code"], -32602);
        assert!(!dir.path().join("x").exists());
    }

    fn assert_find_query_schema(list: &Value) {
        let read = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "read")
            .unwrap();
        assert_eq!(
            read["inputSchema"]["properties"]["query"]["properties"]["entries"]["type"],
            "boolean"
        );
        let find = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "find")
            .unwrap();
        let properties = &find["inputSchema"]["properties"];
        assert_eq!(properties["fuzzy"]["type"], "string");
        assert_eq!(
            properties["hidden"]["oneOf"],
            json!([{"type":"boolean"},{"type":"string","enum":["windows"]}])
        );
        let queries = &properties["queries"];
        assert_eq!(queries["type"], "array");
        assert_eq!(queries["minItems"], 1);
        assert_eq!(queries["items"]["type"], "object");
        assert_eq!(queries["items"]["additionalProperties"], false);
        let fields = queries["items"]["properties"].as_object().unwrap();
        let top = properties.as_object().unwrap();
        for (name, schema) in top {
            if matches!(
                name.as_str(),
                "queries" | "hidden" | "no_ignore" | "then_read"
            ) {
                assert!(!fields.contains_key(name));
                continue;
            }
            let field = fields.get(name).unwrap().as_object().unwrap();
            assert!(!field.contains_key("description"));
            let source = schema.as_object().unwrap();
            assert_eq!(
                field.len(),
                source.len() - usize::from(source.contains_key("description"))
            );
            for (constraint, value) in source {
                if constraint == "description" || (name == "out" && constraint == "enum") {
                    continue;
                }
                assert_eq!(field.get(constraint), Some(value), "{name}.{constraint}");
            }
        }
        assert!(fields.keys().all(|name| top.contains_key(name)));
        assert_eq!(
            queries["items"]["properties"]["out"]["enum"],
            json!(["data", "stat", "summary", "names"])
        );
    }

    #[test]
    fn tool_schemas_and_structured_reply() {
        let tools: Value = serde_json::from_str(include_str!("tools.json")).unwrap();
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 6);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let schema = &tool["inputSchema"];
            assert!(schema.get("oneOf").is_none());
            assert_eq!(schema["additionalProperties"], false);
            let props = &schema["properties"];
            if name == "git" {
                assert_eq!(tool["annotations"]["readOnlyHint"], true);
                assert_eq!(props["path"]["type"], "string");
                assert_eq!(props["status"]["type"], "boolean");
                assert_eq!(props["log"]["type"], "integer");
                assert_eq!(props["paths"]["items"]["type"], "string");
                assert_eq!(props["offset"]["type"], "integer");
                assert!(props.get("out").is_none());
                assert!(props.get("then_read").is_none());
                assert_eq!(props["diff"]["enum"], json!(["worktree", "staged", "both"]));
                assert_eq!(props["log"]["minimum"], 1);
                assert_eq!(props["paths"]["minItems"], 1);
                assert_eq!(props["offset"]["minimum"], 0);
                assert_eq!(props.as_object().unwrap().len(), 6);
                continue;
            }
            if name == "grep" {
                assert_eq!(props["paths"]["type"], "array");
                assert_eq!(props["definitions"]["type"], "boolean");
                assert_eq!(props["pattern"]["oneOf"][0]["type"], "string");
                assert_eq!(props["pattern"]["oneOf"][1]["items"]["type"], "string");
                assert_eq!(props["context"]["oneOf"][0]["type"], "integer");
                assert_eq!(props["context"]["oneOf"][1]["minItems"], 2);
                assert_eq!(props["context"]["oneOf"][1]["maxItems"], 2);
                assert_eq!(props["paths"]["minItems"], 1);
                assert_eq!(props["paths"]["items"]["type"], "string");
                assert_eq!(props["max_per_file"]["type"], "integer");
                assert_eq!(props["max_per_file"]["minimum"], 1);
                assert_eq!(schema["not"]["required"], json!(["path", "paths"]));
            }
            let outputs = match name {
                "read" => json!(["data", "ref", "stat", "sha256"]),
                "find" => json!(["data", "ref", "stat", "summary", "names"]),
                "grep" => json!(["data", "ref"]),
                _ => json!(["data"]),
            };
            assert_eq!(props["out"]["enum"], outputs);
            assert_eq!(props.get("then_read").is_some(), name != "read");
        }
        let data = json!({"path":"中文", "rev":"abc"});
        let response = flow_reply(Ok(crate::flow::Output::Data(data.clone())));
        assert_eq!(response["structuredContent"], data);
        assert_eq!(
            serde_json::from_str::<Value>(response["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            data
        );
        let oversized = flow_reply(Ok(crate::flow::Output::Data(
            json!({"text":"x".repeat(20_000)}),
        )));
        assert_eq!(oversized["isError"], true);
        assert!(oversized.get("structuredContent").is_none());
    }

    #[test]
    fn recall_across_requests_and_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = root(dir.path(), true);
        let cancel = AtomicBool::new(false);
        let mut first = crate::recall::Recall::default();
        let call = |args: Value| modern("tools/call", json!({"name":"read","arguments":args}));
        let saved = reply_with_memory(
            &root,
            &call(json!({"stash":"hello 中文"})),
            &cancel,
            &mut first,
            false,
        );
        let key = saved["result"]["structuredContent"]["ref"]
            .as_str()
            .unwrap();
        let request = call(json!({"ref":key}));
        let page = reply_with_memory(&root, &request, &cancel, &mut first, false);
        assert_eq!(page["result"]["structuredContent"]["text"], "hello 中文");
        let other = reply_with_memory(
            &root,
            &request,
            &cancel,
            &mut crate::recall::Recall::default(),
            false,
        );
        assert_eq!(other["result"]["isError"], true);
        let invalid = reply_with_memory(
            &root,
            &call(json!({"stash":"x","budget":1})),
            &cancel,
            &mut first,
            false,
        );
        assert_eq!(invalid["result"]["isError"], true);
        let write = modern(
            "tools/call",
            json!({"name":"write","arguments":{"path":"x","text":"x"}}),
        );
        assert_eq!(
            reply_with_memory(&root, &write, &cancel, &mut first, false)["error"]["code"],
            -32602
        );
    }

    #[test]
    fn legacy_and_invalid_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = root(dir.path(), false);
        let cancel = AtomicBool::new(false);
        let init = json!({"jsonrpc":"2.0","id":7,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{}}});
        let response = reply(&root, &init, &cancel);
        assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
        assert!(response["result"].get("resultType").is_none());
        let bad = json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}});
        assert_eq!(reply(&root, &bad, &cancel)["error"]["code"], -32602);
        let mut bad = modern("server/discover", json!({}));
        bad["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] =
            json!("secret".repeat(1000));
        let result = reply(&root, &bad, &cancel).to_string();
        assert!(!result.contains("secret"));
    }

    #[test]
    fn frame_and_cli_boundaries() {
        let mut input = Cursor::new(b"{}\nabc\npartial".to_vec());
        assert_eq!(frame(&mut input).unwrap().unwrap(), (b"{}".to_vec(), false));
        assert_eq!(
            frame(&mut input).unwrap().unwrap(),
            (b"abc".to_vec(), false)
        );
        assert!(frame(&mut input).unwrap().is_none());
        assert!(options(["--read-root".into(), "skills=".into()]).is_err());
        assert!(options(["--read-root".into(), "Skills=C:/x".into()]).is_err());
        assert!(options(["--unknown".into()]).is_err());
    }

    #[test]
    fn json_structure_budget_ignores_string_content() {
        let text = json!({"text": "[{,:\"\\}]".repeat(100_000)}).to_string();
        assert!(json_budget(text.as_bytes()).is_some());
        assert!(json_budget("[".repeat(MAX_JSON_DEPTH + 1).as_bytes()).is_none());
        let many = format!("[{}]", "0,".repeat(MAX_JSON_STRUCTURE));
        assert!(json_budget(many.as_bytes()).is_none());
        assert!(json_budget(b"{}").unwrap() > 2);
    }

    // The test harness provides a child process running the actual stdio server.
    #[test]
    fn child_server() {
        if let Some(path) = std::env::var_os("CODEX_FILES_TEST_CHILD") {
            serve(root(std::path::Path::new(&path), false), false);
        }
    }

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn child(dir: &std::path::Path) -> ChildGuard {
        ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "protocol::tests::child_server", "--quiet"])
                .env("CODEX_FILES_TEST_CHILD", dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn client(child: &mut ChildGuard) -> (std::process::ChildStdin, mpsc::Receiver<Value>) {
        let input = child.0.stdin.take().unwrap();
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(value);
                }
            }
        });
        (input, rx)
    }

    #[test]
    fn stdio_recall_lives_until_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = child(dir.path());
        let (mut input, replies) = client(&mut first);
        let request = |id: i32, args: Value| {
            json!({"jsonrpc":"2.0","id":id,
            "method":"tools/call","params":{"name":"read","arguments":args}})
        };
        writeln!(input, "{}", request(1, json!({"stash":"cached 中文"}))).unwrap();
        input.flush().unwrap();
        let saved = replies.recv_timeout(Duration::from_secs(8)).unwrap();
        let key = saved["result"]["structuredContent"]["ref"]
            .as_str()
            .unwrap();
        writeln!(input, "{}", request(2, json!({"ref":key}))).unwrap();
        input.flush().unwrap();
        let page = replies.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(page["result"]["structuredContent"]["text"], "cached 中文");
        drop(input);
        wait_exit(&mut first.0);
        let mut second = child(dir.path());
        let (mut input, replies) = client(&mut second);
        writeln!(input, "{}", request(3, json!({"ref":key}))).unwrap();
        input.flush().unwrap();
        let unavailable = replies.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(unavailable["result"]["isError"], true);
        drop(input);
        wait_exit(&mut second.0);
    }

    fn wait_exit(child: &mut Child) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(Instant::now() < deadline, "server did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn bidirectional_overload_preserves_accepted_requests() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.txt"), "hello").unwrap();
        let mut child = child(dir.path());
        let mut input = child.0.stdin.take().unwrap();
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        for id in 0..600 {
            let request = if id < 320 {
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                    "params":{"name":"read","arguments":{"files":["small.txt"]}}})
            } else {
                json!({"jsonrpc":"2.0","id":id,"method":"ping"})
            };
            writeln!(input, "{request}").unwrap();
        }
        input.flush().unwrap();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..600 {
            let r = rx.recv_timeout(Duration::from_secs(8)).unwrap();
            assert!(r.get("result").is_some() || r["error"]["code"] == -32000);
            let id = r["id"].as_i64().unwrap();
            if id < 320 {
                assert!(
                    r["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("hello")
                );
            }
            assert!(ids.insert(id));
        }
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":601,"method":"ping"})
        )
        .unwrap();
        input.flush().unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(8)).unwrap()["id"], 601);
        drop(input);
        wait_exit(&mut child.0);
    }

    #[test]
    fn eof_stops_with_full_unread_stdout() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("large.txt"), "x".repeat(64_000)).unwrap();
        let mut child = child(dir.path());
        let mut input = child.0.stdin.take().unwrap();
        let mut stdout = child.0.stdout.take().unwrap();
        // Keep the output pipe open without draining it.
        for id in 0..32 {
            writeln!(input, "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"read\",\"arguments\":{{\"files\":[\"large.txt\"],\"budget\":64000}}}}}}").unwrap();
        }
        input.flush().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut first = [0u8; 1];
            let result = stdout.read_exact(&mut first);
            let _ = tx.send((result, stdout));
        });
        let (first, stdout) = rx.recv_timeout(Duration::from_secs(8)).unwrap();
        first.unwrap();
        // The first large response now exceeds the remaining pipe capacity.
        thread::sleep(Duration::from_millis(100));
        drop(input);
        wait_exit(&mut child.0);
        drop(stdout);
    }

    #[test]
    fn byte_overload_is_rejected_without_closing_connection() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let mut child = child(dir.path());
        let mut input = child.0.stdin.take().unwrap();
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        input
            .write_all(br#"{"jsonrpc":"2.0","id":700,"method":"ping","padding":""#)
            .unwrap();
        io::copy(&mut io::repeat(b'x').take(25 * 1024 * 1024), &mut input).unwrap();
        input.write_all(b"\"}\n").unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":701,"method":"ping"})
        )
        .unwrap();
        input.flush().unwrap();
        let mut replies = HashMap::new();
        for _ in 0..2 {
            let r = rx.recv_timeout(Duration::from_secs(15)).unwrap();
            replies.insert(r["id"].as_i64().unwrap(), r);
        }
        assert_eq!(replies[&700]["error"]["code"], -32000);
        assert!(replies[&701].get("result").is_some());
        drop(input);
        wait_exit(&mut child.0);
    }
}

use crate::codec::REPLY_BYTES;
use crate::fsroot::{Kind, Root};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const LIMIT: usize = 32 * 1024 * 1024;

fn ordinary_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}
fn read_page(mut reader: impl Read, skip: usize) -> Result<(Vec<u8>, usize), String> {
    let mut output = Vec::new();
    let mut line = Vec::new();
    let mut total = 0usize;
    let mut full = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if line.len() <= REPLY_BYTES {
                line.push(b);
            }
            if b == b'\n' {
                if total >= skip && !full {
                    if line.len() > REPLY_BYTES {
                        if output.is_empty() {
                            return Err("Git output line exceeds response budget".into());
                        }
                        full = true;
                    } else if output.len() + line.len() > REPLY_BYTES {
                        full = true;
                    } else {
                        output.extend_from_slice(&line);
                    }
                }
                total += 1;
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        if total >= skip && !full {
            if line.len() > REPLY_BYTES || output.len() + line.len() > REPLY_BYTES {
                if output.is_empty() {
                    return Err("Git output line exceeds response budget".into());
                }
            } else {
                output.extend_from_slice(&line);
            }
        }
        total += 1;
    }
    Ok((output, total))
}

fn git_binary(root: &Path) -> Result<PathBuf, String> {
    let mut candidates = vec![];
    #[cfg(windows)]
    {
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.is_absolute()
                    && !dir
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    candidates.push(dir.join("git.exe"));
                }
            }
        }
        candidates.push(PathBuf::from(r"C:\Program Files\Git\cmd\git.exe"));
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\Git\cmd\git.exe"));
    }
    #[cfg(not(windows))]
    {
        candidates.push(PathBuf::from("/usr/bin/git"));
        candidates.push(PathBuf::from("/usr/local/bin/git"));
    }
    let root = ordinary_path(root);
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| ordinary_path(&p));
    let repository = root
        .ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(&root);
    candidates
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .map(|p| ordinary_path(&p))
        .find(|p| {
            p.is_file()
                && !crate::fsroot::inside(repository, p)
                && !cwd.as_ref().is_some_and(|c| crate::fsroot::inside(c, p))
        })
        .ok_or_else(|| "trusted Git installation not found".into())
}

fn bounded_read(mut reader: impl Read) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let mut overflow = false;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if data.len() + n <= LIMIT {
            data.extend_from_slice(&buf[..n]);
        } else {
            overflow = true;
        }
    }
    if overflow {
        Err("Git output exceeds the 32 MiB collection limit; narrow paths".into())
    } else {
        Ok(data)
    }
}

fn run(
    git: &Path,
    cwd: &Path,
    args: &[&str],
    cancel: &AtomicBool,
) -> Result<(i32, Vec<u8>, String), String> {
    let (code, out, err, _) = run_capture(git, cwd, args, cancel, None)?;
    Ok((code, out, err))
}

fn run_capture(
    git: &Path,
    cwd: &Path,
    args: &[&str],
    cancel: &AtomicBool,
    skip: Option<usize>,
) -> Result<(i32, Vec<u8>, String, usize), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut cmd = Command::new(git);
    cmd.current_dir(cwd).env_clear();
    #[cfg(windows)]
    if let Some(v) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", v);
    }
    #[cfg(not(windows))]
    cmd.env("PATH", "/usr/bin:/bin");
    // Keep normal configuration discovery so filter checks see the same configuration.
    for key in [
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "XDG_CONFIG_HOME",
        "PROGRAMDATA",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_PAGER", "cat")
        .args([
            "--no-optional-locks",
            "--no-lazy-fetch",
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "log.showSignature=false",
            "-c",
            "diff.external=",
            "-c",
            "submodule.recurse=false",
            "-c",
            "status.submoduleSummary=false",
            "-c",
            "status.relativePaths=false",
            "-c",
            "diff.submodule=short",
            "-c",
            "color.ui=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot start Git: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    std::thread::scope(|scope| {
        let out = scope.spawn(move || match skip {
            Some(n) => read_page(stdout, n),
            None => bounded_read(stdout).map(|v| (v, 0)),
        });
        let err = scope.spawn(move || bounded_read(stderr));
        let status = loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e.to_string());
                }
            }
        };
        let (output, total) = out.join().map_err(|_| "Git reader failed")??;
        let errors = err.join().map_err(|_| "Git reader failed")??;
        let errors = String::from_utf8(errors).map_err(|_| "invalid Git diagnostic encoding")?;
        Ok((status.code().unwrap_or(-1), output, errors, total))
    })
}

fn checked(git: &Path, cwd: &Path, args: &[&str], cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let (code, out, err) = run(git, cwd, args, cancel)?;
    if code == 0 && err.is_empty() {
        Ok(out)
    } else {
        Err(format!(
            "Git {} failed or reported a warning: {}",
            args[0],
            err.trim()
        ))
    }
}

// A required filter without a command fails if Git needs to apply it. This
// avoids executing repository-configured programs or reporting false changes.
fn filter_overrides(git: &Path, cwd: &Path, cancel: &AtomicBool) -> Result<Vec<String>, String> {
    let (code, config, err) = run(
        git,
        cwd,
        &[
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process|required)$",
        ],
        cancel,
    )?;
    if !err.is_empty() || !matches!(code, 0 | 1) || (code == 1 && !config.is_empty()) {
        return Err(format!("Git config failed (exit {code}): {}", err.trim()));
    }
    let config = std::str::from_utf8(&config).map_err(|_| "invalid Git filter name encoding")?;
    let mut drivers = std::collections::BTreeSet::new();
    for key in config.split('\0').filter(|s| !s.is_empty()) {
        let name = key
            .strip_prefix("filter.")
            .and_then(|s| s.rsplit_once('.').map(|(n, _)| n))
            .ok_or("invalid Git filter name")?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(
                "Git filter name cannot be safely overridden; use the native terminal".into(),
            );
        }
        drivers.insert(name);
    }
    let mut options = Vec::new();
    for name in drivers {
        for setting in [
            format!("filter.{name}.clean="),
            format!("filter.{name}.process="),
            format!("filter.{name}.required=true"),
        ] {
            options.push("-c".into());
            options.push(setting);
        }
    }
    Ok(options)
}

fn query(
    git: &Path,
    cwd: &Path,
    command: &[String],
    overrides: &[String],
    skip: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, usize), String> {
    let args: Vec<&str> = overrides
        .iter()
        .chain(command)
        .map(String::as_str)
        .collect();
    let (code, output, err, total) = run_capture(git, cwd, &args, cancel, Some(skip))?;
    if code == 128
        && command[0] == "log"
        && output.is_empty()
        && let Some(branch) = err
            .strip_prefix("fatal: your current branch '")
            .and_then(|s| s.strip_suffix("' does not have any commits yet\n"))
    {
        // Confirm the diagnostic names the current symbolic branch and that
        // its ref is absent. Preserve every other Git failure unchanged.
        let reference = checked(git, cwd, &["symbolic-ref", "-q", "HEAD"], cancel)?;
        let reference = std::str::from_utf8(&reference).map_err(|_| "invalid HEAD reference")?;
        if reference.strip_suffix('\n') == Some(&format!("refs/heads/{branch}")) {
            let (exists, _, ref_err) = run(
                git,
                cwd,
                &["show-ref", "--verify", "--quiet", reference.trim_end()],
                cancel,
            )?;
            if exists == 1 && ref_err.is_empty() {
                return Ok((vec![], 0));
            }
        }
    }
    if code != 0 || !err.is_empty() {
        return Err(format!(
            "Git {} failed or reported a warning (exit {code}): {}",
            command[0],
            err.trim()
        ));
    }
    std::str::from_utf8(&output).map_err(|_| "invalid Git output encoding")?;
    Ok((output, total))
}

fn validate_worktree_paths(
    git: &Path,
    cwd: &Path,
    paths: &[&str],
    cancel: &AtomicBool,
) -> Result<(), String> {
    let top = checked(git, cwd, &["rev-parse", "--show-toplevel"], cancel)?;
    let top = std::str::from_utf8(&top).map_err(|_| "invalid Git worktree path encoding")?;
    let top = Path::new(top.trim_end_matches(['\r', '\n']))
        .canonicalize()
        .map_err(|e| format!("cannot resolve Git worktree: {e}"))?;
    let top = ordinary_path(&top);
    let cwd = cwd
        .canonicalize()
        .map_err(|e| format!("cannot resolve Git directory: {e}"))?;
    let cwd = ordinary_path(&cwd);
    for path in paths {
        let joined = cwd.join(ordinary_path(Path::new(path)));
        let mut normalized = PathBuf::new();
        for part in joined.components() {
            match part {
                std::path::Component::CurDir => (),
                std::path::Component::ParentDir => {
                    if !normalized.pop() {
                        return Err("Git path is outside the worktree".into());
                    }
                }
                _ => normalized.push(part.as_os_str()),
            }
        }
        if !crate::fsroot::inside(&top, &normalized) {
            return Err(format!("Git path is outside the worktree: {path}"));
        }
    }
    Ok(())
}

pub fn call(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Value, String> {
    let object = args.as_object().ok_or("arguments must be an object")?;
    for key in object.keys() {
        if !["path", "status", "diff", "log", "paths", "offset"].contains(&key.as_str()) {
            return Err(format!("unknown Git argument: {key}"));
        }
    }
    let path = match object.get("path") {
        None => ".",
        Some(v) => v.as_str().ok_or("path must be a string")?,
    };
    let cwd = root.resolve(path, Kind::Entry)?;
    if !cwd.is_dir() {
        return Err("Git path must be a directory".into());
    }
    let diff = match object.get("diff") {
        None => None,
        Some(v) => match v.as_str() {
            Some(s @ ("worktree" | "staged" | "both")) => Some(s),
            _ => return Err("diff must be worktree, staged or both".into()),
        },
    };
    let log = match object.get("log") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|n| *n > 0 && *n <= i32::MAX as u64)
                .ok_or("log must be an integer from 1 to 2147483647")?,
        ),
    };
    let status = match object.get("status") {
        None => diff.is_none() && log.is_none(),
        Some(v) => v.as_bool().ok_or("status must be a boolean")?,
    };
    let offset = match object.get("offset") {
        None => 0,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("offset must be a nonnegative integer")?,
    };
    let paths: Vec<&str> = match object.get("paths") {
        None => vec![],
        Some(v) => {
            let arr = v
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or("paths must be a nonempty array")?;
            arr.iter()
                .map(|p| {
                    p.as_str()
                        .filter(|s| !s.is_empty() && !s.contains('\0'))
                        .ok_or_else(|| "paths must contain nonempty strings".to_string())
                })
                .collect::<Result<_, _>>()?
        }
    };
    if !status && diff.is_none() && log.is_none() {
        return Err("select status, diff or log".into());
    }
    let git = git_binary(&cwd)?;
    // Status itself verifies the worktree when no paths are supplied.
    let validate = !paths.is_empty() || (!status && matches!(diff, Some("worktree" | "both")));
    let filters = status || matches!(diff, Some("worktree" | "both"));
    let overrides = if validate && filters {
        std::thread::scope(|scope| {
            let validation = scope.spawn(|| validate_worktree_paths(&git, &cwd, &paths, cancel));
            let overrides = filter_overrides(&git, &cwd, cancel);
            validation
                .join()
                .map_err(|_| "Git validation worker failed".to_string())??;
            overrides
        })?
    } else {
        if validate {
            validate_worktree_paths(&git, &cwd, &paths, cancel)?;
        }
        if filters {
            filter_overrides(&git, &cwd, cancel)?
        } else {
            vec![]
        }
    };
    let mut queries: Vec<(&str, Vec<String>)> = vec![];
    if status {
        queries.push((
            "status",
            vec![
                "status".into(),
                "--short".into(),
                "--branch".into(),
                "--untracked-files=normal".into(),
                "--ignore-submodules=dirty".into(),
            ],
        ));
    }
    if matches!(diff, Some("worktree" | "both")) {
        queries.push((
            "worktree",
            vec![
                "diff".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-relative".into(),
                "--ignore-submodules=dirty".into(),
                "--numstat".into(),
            ],
        ));
    }
    if matches!(diff, Some("staged" | "both")) {
        queries.push((
            "staged",
            vec![
                "diff".into(),
                "--cached".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-relative".into(),
                "--ignore-submodules=dirty".into(),
                "--numstat".into(),
            ],
        ));
    }
    if let Some(n) = log {
        queries.push((
            "log",
            vec![
                "log".into(),
                "--no-show-signature".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--oneline".into(),
                "-n".into(),
                n.to_string(),
            ],
        ));
    }
    for (_, command) in &mut queries {
        command.push("--".into());
        command.extend(paths.iter().map(|s| s.to_string()));
    }
    let outputs = if offset == 0 && queries.len() == 1 {
        Some(vec![query(
            &git,
            &cwd,
            &queries[0].1,
            &overrides,
            0,
            cancel,
        )?])
    } else if offset == 0 {
        Some(std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            for (key, command) in &queries {
                let git = &git;
                let cwd = &cwd;
                let overrides = &overrides;
                jobs.push((
                    key,
                    scope.spawn(move || query(git, cwd, command, overrides, 0, cancel)),
                ));
            }
            jobs.into_iter()
                .map(|(_, job)| {
                    job.join()
                        .map_err(|_| "Git query worker failed".to_string())?
                })
                .collect::<Result<Vec<_>, String>>()
        })?)
    } else {
        None
    };
    let mut result = serde_json::Map::new();
    if status || diff.is_some() {
        result.insert("submodules".into(), json!("commits_only"));
    }
    // Reserve the serialized containers and the largest possible next value.
    let mut budget = result.clone();
    for (section, _) in &queries {
        budget.insert((*section).into(), json!([]));
    }
    budget.insert("next".into(), json!(usize::MAX));
    let mut size = serde_json::to_vec(&budget)
        .map_err(|e| e.to_string())?
        .len();
    let mut cursor = offset;
    let mut skip = offset;
    let mut more = false;
    for (index, (key, command)) in queries.iter().enumerate() {
        let (output, total) = match &outputs {
            Some(outputs) => outputs[index].clone(),
            None => query(&git, &cwd, command, &overrides, skip, cancel)?,
        };
        let available = total.saturating_sub(skip);
        skip = skip.saturating_sub(total);
        let text = std::str::from_utf8(&output).map_err(|_| "invalid Git output encoding")?;
        let mut lines = vec![];
        for line in text.lines() {
            let encoded = serde_json::to_vec(line).map_err(|e| e.to_string())?.len();
            let added = encoded + usize::from(!lines.is_empty());
            if size + added > REPLY_BYTES {
                if cursor == offset {
                    return Err("Git output line exceeds the response budget".into());
                }
                more = true;
                break;
            }
            size += added;
            lines.push(json!(line));
            cursor += 1;
        }
        if !more && lines.len() < available {
            more = true;
        }
        if !lines.is_empty() || available == 0 {
            result.insert((*key).into(), Value::Array(lines));
        }
        if more {
            break;
        }
    }
    if more {
        result.insert("next".into(), json!(cursor));
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};

    fn setup() -> (tempfile::TempDir, PathBuf, Root) {
        let dir = tempfile::tempdir().unwrap();
        let git = git_binary(dir.path()).unwrap();
        let run = |args: &[&str]| {
            checked(&git, dir.path(), args, &AtomicBool::new(false)).unwrap();
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "core.autocrlf", "false"]);
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        (dir, git, root)
    }

    #[test]
    fn git_read_queries_and_unborn_head() {
        let (dir, git, root) = setup();
        let cancel = AtomicBool::new(false);
        let empty = call(
            &root,
            &json!({"status":true,"diff":"both","log":2}),
            &cancel,
        )
        .unwrap();
        assert_eq!(empty["log"], json!([]));
        assert!(empty["status"][0].as_str().unwrap().contains("main"));
        fs::write(dir.path().join("a"), "one\n").unwrap();
        checked(&git, dir.path(), &["add", "--", "a"], &cancel).unwrap();
        checked(&git, dir.path(), &["commit", "-m", "first"], &cancel).unwrap();
        fs::write(dir.path().join("a"), "one\ntwo\n").unwrap();
        fs::write(dir.path().join("b"), "new\n").unwrap();
        checked(&git, dir.path(), &["add", "--", "b"], &cancel).unwrap();
        let result = call(
            &root,
            &json!({"status":true,"diff":"both","log":2}),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["worktree"], json!(["1\t0\ta"]));
        assert_eq!(result["staged"], json!(["1\t0\tb"]));
        assert!(result["log"][0].as_str().unwrap().ends_with("first"));
        let literal = call(&root, &json!({"diff":"both","paths":["--stat"]}), &cancel).unwrap();
        assert_eq!(literal["worktree"], json!([]));
        assert_eq!(literal["staged"], json!([]));
        cancel.store(true, Ordering::Relaxed);
        assert!(call(&root, &json!({}), &cancel).is_err());
    }

    #[test]
    fn git_read_pages_and_rejects_filters() {
        let (dir, git, root) = setup();
        let cancel = AtomicBool::new(false);
        const FILES: usize = 205;
        for n in 0..FILES {
            fs::write(dir.path().join(format!("f{n:04}_{}", "x".repeat(65))), "x").unwrap();
        }
        let first = call(&root, &json!({}), &cancel).unwrap();
        let next = first["next"].as_u64().unwrap();
        let second = call(&root, &json!({"offset":next}), &cancel).unwrap();
        assert!(second.get("next").is_none());
        assert_eq!(
            first["status"].as_array().unwrap().len() + second["status"].as_array().unwrap().len(),
            FILES + 1
        );
        fs::write(dir.path().join(".gitattributes"), "tracked filter=demo\n").unwrap();
        fs::write(dir.path().join("tracked"), "one").unwrap();
        checked(&git, dir.path(), &["add", "--", "tracked"], &cancel).unwrap();
        checked(
            &git,
            dir.path(),
            &["config", "filter.demo.clean", "echo unsafe"],
            &cancel,
        )
        .unwrap();
        fs::write(dir.path().join("tracked"), "two").unwrap();
        let err = call(&root, &json!({}), &cancel).unwrap_err();
        assert!(err.contains("filter 'demo' failed"), "{err}");
    }

    #[test]
    fn git_read_relative_paths_and_display_config() {
        let (dir, git, root) = setup();
        let cancel = AtomicBool::new(false);
        checked(&git, dir.path(), &["config", "color.ui", "always"], &cancel).unwrap();
        checked(
            &git,
            dir.path(),
            &["config", "core.quotePath", "false"],
            &cancel,
        )
        .unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/中文"), "x\n").unwrap();
        checked(&git, dir.path(), &["add", "--", "sub/中文"], &cancel).unwrap();
        let result = call(
            &root,
            &json!({"path":"sub", "status":true, "diff":"staged", "paths":["中文"]}),
            &cancel,
        )
        .unwrap();
        let sub = dir.path().join("sub");
        let expected = checked(
            &git,
            &sub,
            &[
                "status",
                "--short",
                "--branch",
                "--ignore-submodules=dirty",
                "--",
                "中文",
            ],
            &cancel,
        )
        .unwrap();
        let expected: Vec<_> = std::str::from_utf8(&expected).unwrap().lines().collect();
        assert_eq!(result["status"], json!(expected));
        let expected = checked(
            &git,
            &sub,
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "--",
                "中文",
            ],
            &cancel,
        )
        .unwrap();
        let expected: Vec<_> = std::str::from_utf8(&expected).unwrap().lines().collect();
        assert_eq!(result["staged"], json!(expected));
        assert_eq!(result["submodules"], "commits_only");
    }

    #[test]
    fn git_read_pages_at_section_boundary() {
        let (dir, git, root) = setup();
        let cancel = AtomicBool::new(false);
        checked(
            &git,
            dir.path(),
            &["config", "status.showUntrackedFiles", "no"],
            &cancel,
        )
        .unwrap();
        let staged = "s".repeat(120);
        fs::write(dir.path().join(&staged), "x\n").unwrap();
        checked(&git, dir.path(), &["add", "--", &staged], &cancel).unwrap();
        for n in 0..100 {
            fs::write(dir.path().join(format!("f{n:04}_{}", "x".repeat(103))), "x").unwrap();
        }
        let first = call(&root, &json!({"status":true,"diff":"staged"}), &cancel).unwrap();
        assert!(serde_json::to_vec(&first).unwrap().len() <= REPLY_BYTES);
        assert_eq!(first["status"].as_array().unwrap().len(), 102);
        assert!(first.get("staged").is_none());
        let next = first["next"].as_u64().unwrap();
        let second = call(
            &root,
            &json!({"status":true,"diff":"staged","offset":next}),
            &cancel,
        )
        .unwrap();
        assert_eq!(second["staged"], json!([format!("1\t0\t{staged}")]));
        assert!(second.get("next").is_none());
    }

    #[test]
    fn git_read_nested_relative_paths_and_diff_config() {
        let (dir, git, root) = setup();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), "one\n").unwrap();
        checked(&git, dir.path(), &["add", "--", "a"], &cancel).unwrap();
        checked(&git, dir.path(), &["commit", "-m", "initial"], &cancel).unwrap();
        fs::write(dir.path().join("a"), "one\ntwo\n").unwrap();
        checked(&git, dir.path(), &["add", "--", "a"], &cancel).unwrap();
        fs::write(dir.path().join("a"), "one\ntwo\nthree\n").unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        checked(
            &git,
            dir.path(),
            &["config", "diff.relative", "true"],
            &cancel,
        )
        .unwrap();
        checked(
            &git,
            dir.path(),
            &["config", "status.relativePaths", "true"],
            &cancel,
        )
        .unwrap();
        let out = call(
            &root,
            &json!({"path":"nested","paths":["../a"],"status":true,"diff":"both"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(out["status"][1], "MM a");
        assert_eq!(out["worktree"], json!(["1\t0\ta"]));
        assert_eq!(out["staged"], json!(["1\t0\ta"]));
        let absolute = dir.path().join("a");
        let absolute = absolute.to_str().unwrap();
        let out = call(
            &root,
            &json!({"path":"nested","paths":[absolute],"status":true,"diff":"both"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(out["worktree"], json!(["1\t0\ta"]));
        assert_eq!(out["staged"], json!(["1\t0\ta"]));
        fs::remove_file(absolute).unwrap();
        let deleted = call(
            &root,
            &json!({"paths":[absolute],"diff":"worktree"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(deleted["worktree"], json!(["0\t2\ta"]));
    }

    #[test]
    fn git_read_rejects_non_worktrees_and_outside_paths() {
        let cancel = AtomicBool::new(false);
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("a"), "same").unwrap();
        fs::write(outside.path().join("b"), "same").unwrap();
        let root = Root::new(outside.path(), false, BTreeMap::new()).unwrap();
        assert!(
            call(
                &root,
                &json!({"diff":"worktree","paths":["a","b"]}),
                &cancel
            )
            .is_err()
        );
        let (dir, git, root) = setup();
        assert!(call(&root, &json!({"log":1,"paths":["../x"]}), &cancel).is_err());
        let outside_path = outside.path().join("a");
        assert!(
            call(
                &root,
                &json!({"status":true,"paths":[outside_path]}),
                &cancel
            )
            .is_err()
        );
        checked(
            &git,
            dir.path(),
            &["init", "--bare", "-b", "main", "bare"],
            &cancel,
        )
        .unwrap();
        assert!(call(&root, &json!({"path":"bare","diff":"worktree"}), &cancel).is_err());
    }

    #[test]
    fn git_read_unborn_log_preserves_other_errors() {
        let (dir, _, root) = setup();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            call(&root, &json!({"log":1}), &cancel).unwrap()["log"],
            json!([])
        );
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        let escaped = format!("../{name}/a");
        assert!(call(&root, &json!({"log":1,"paths":[escaped]}), &cancel).is_err());
        assert!(call(&root, &json!({"log":2147483648u64}), &cancel).is_err());
    }
}

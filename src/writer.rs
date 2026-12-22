use crate::codec::{self, MAX_BYTES};
use crate::fsroot::{Kind, Root};
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const MAX_TEXT: usize = MAX_BYTES * 3;

const MAX_EDITS: usize = 64;

#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
pub(crate) enum Step {
    Count(usize),
    Position(Position),
}

impl Step {
    fn count(self) -> usize {
        match self {
            Self::Count(n) => n,
            Self::Position(_) => 1,
        }
    }

    fn position(self) -> Option<Position> {
        match self {
            Self::Count(_) => None,
            Self::Position(p) => Some(p),
        }
    }
}

fn default_step() -> Step {
    Step::Count(1)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Position {
    Before,
    After,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replacement<'a> {
    pub(crate) old: &'a str,
    pub(crate) new: &'a str,
    #[serde(default = "default_step", rename = "count")]
    pub(crate) step: Step,
}

impl<'a> Replacement<'a> {
    pub(crate) fn new(old: &'a str, new: &'a str, step: Step) -> Self {
        Self { old, new, step }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit<'a> {
    path: &'a str,
    old: Option<&'a str>,
    new: Option<&'a str>,
    count: Option<usize>,
    edits: Option<Vec<Replacement<'a>>>,
    rev: Option<&'a str>,
    encoding: Option<&'a str>,
    #[serde(default)]
    dry_run: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs<'a> {
    path: &'a str,
    text: &'a str,
    rev: Option<&'a str>,
    encoding: Option<&'a str>,
}

fn normalized(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') {
        return Cow::Borrowed(s);
    }
    let mut result = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('\r') {
        result.push_str(&rest[..i]);
        result.push('\n');
        rest = &rest[i + if rest[i..].starts_with("\r\n") { 2 } else { 1 }..];
    }
    result.push_str(rest);
    Cow::Owned(result)
}

fn ending(s: &str) -> &'static str {
    let crlf = s.matches("\r\n").count();
    let lf = s.matches('\n').count() - crlf;
    let cr = s.matches('\r').count() - crlf;
    if crlf >= lf && crlf >= cr && crlf != 0 {
        "\r\n"
    } else if cr > lf {
        "\r"
    } else {
        "\n"
    }
}

fn with_ending(s: &str, e: &str) -> String {
    let normalized = normalized(s);
    if e == "\n" {
        normalized.into_owned()
    } else {
        normalized.replace('\n', e)
    }
}

// Translate a normalized UTF-8 byte span into original UTF-8 byte offsets.
fn advance(s: &str, mut pos: usize, mut len: usize) -> usize {
    let bytes = s.as_bytes();
    while len > 0 {
        let Some(offset) = memchr::memchr(b'\r', &bytes[pos..pos + len]) else {
            return pos + len;
        };
        pos += offset;
        len -= offset;
        if bytes.get(pos + 1) == Some(&b'\n') {
            pos += 2;
        } else {
            pos += 1;
        }
        len -= 1;
    }
    pos
}

fn count_error(
    source: &str,
    old: &str,
    new: &str,
    item: usize,
    expected: usize,
    found: usize,
    more: bool,
) -> String {
    let mut lines = Vec::new();
    let mut matches = Vec::new();
    let (mut pos, mut line) = (0, 1);
    for _ in 0..if found == 0 { 0 } else { 5 } {
        let Some(offset) = source[pos..].find(old) else {
            break;
        };
        let at = pos + offset;
        line += source[pos..at].matches('\n').count();
        lines.push(line.to_string());
        if matches.len() < 3 {
            let start = source[..at].rfind('\n').map_or(0, |p| p + 1);
            let end = source[at..].find('\n').map_or(source.len(), |p| at + p);
            let before: String = source[start..at]
                .chars()
                .rev()
                .take(20)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let prefix = if source[start..at].chars().nth(20).is_some() {
                "…"
            } else {
                ""
            };
            matches.push(format!(
                "{prefix}{} | {}",
                json_hint(&before, 20),
                json_hint(&source[at..end], 40)
            ));
        }
        let next = at + source[at..].chars().next().unwrap().len_utf8();
        line += source[at..next].matches('\n').count();
        pos = next;
    }
    let locations = if lines.is_empty() {
        String::new()
    } else {
        format!(" at lines {}", lines.join(","))
    };
    let more = if more { " or more" } else { "" };
    let mut error =
        format!("edit {item}: expected {expected} matches, found {found}{more}{locations}");
    if found == 0 {
        // Compare short candidates without allocating a string for every line.
        if old.len() <= 256 && !old.contains('\n') {
            let compact: String = old.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.chars().count() >= 5 {
                let mut buffer = String::new();
                let mut candidate = None;
                for (line, actual) in source.lines().enumerate() {
                    if actual.len() > 1024 {
                        continue;
                    }
                    buffer.clear();
                    buffer.extend(actual.chars().filter(|c| !c.is_whitespace()));
                    if buffer.contains(&compact) {
                        if candidate.is_some() {
                            candidate = None;
                            break;
                        }
                        candidate = Some((line, actual));
                    }
                }
                if let Some((line, actual)) = candidate {
                    error.push_str(&format!(
                        "; whitespace differs at line {}: {}",
                        line + 1,
                        json_hint(actual, 100)
                    ));
                }
            }
        }
        if !new.is_empty() && new.len() <= 256 && source.contains(new) {
            error.push_str("; replacement text already exists");
        }
    } else {
        for matched in matches {
            error.push_str(&format!("; match {matched}"));
        }
    }
    if error.len() > 900 {
        let mut end = 900;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
        error.push('…');
    }
    error
}

fn json_hint(s: &str, limit: usize) -> String {
    let mut chars = s.chars();
    let part: String = chars.by_ref().take(limit).collect();
    let json = serde_json::to_string(&part).unwrap();
    if chars.next().is_some() {
        format!("{json}…")
    } else {
        json
    }
}

// Keep separately emitted CR and LF logical newlines from becoming one CRLF.
fn push_piece(result: &mut String, piece: &str) {
    if result.ends_with('\r') && piece.starts_with('\n') {
        result.push('\n');
    }
    result.push_str(piece);
}

fn replace_edits(
    text: &str,
    edits: &[Replacement<'_>],
    cancel: &AtomicBool,
) -> Result<(String, usize), String> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let source = normalized(text);
    let patterns: Vec<_> = edits
        .iter()
        .map(|e| (normalized(e.old), normalized(e.new)))
        .collect();
    let mut pending = BinaryHeap::new();
    let mut counts = vec![0; edits.len()];
    let mut missing = Vec::new();
    for (i, (old, _)) in patterns.iter().enumerate() {
        if let Some(at) = source.find(old.as_ref()) {
            pending.push(Reverse((at, i)));
        } else {
            missing.push(i);
        }
    }
    if !missing.is_empty() {
        let mut error = String::from("file unchanged; ");
        for &i in missing.iter().take(3) {
            let detail = count_error(
                &source,
                &patterns[i].0,
                &patterns[i].1,
                i + 1,
                edits[i].step.count(),
                0,
                false,
            );
            if !error.ends_with("; ") {
                error.push_str("; ");
            }
            if error.len() + detail.len() <= 800 {
                error.push_str(&detail);
            } else {
                error.push_str(&format!(
                    "edit {}: expected {} matches, found 0",
                    i + 1,
                    edits[i].step.count()
                ));
            }
        }
        if missing.len() > 3 {
            let rest = missing[3..]
                .iter()
                .map(|i| (i + 1).to_string())
                .collect::<Vec<_>>()
                .join(",");
            error.push_str(&format!("; other missing edits: {rest}"));
        }
        return Err(error);
    }
    let (mut norm_pos, mut raw_pos) = (0, 0);
    let mut result = String::new();
    let mut first_match = None;
    let mut first_change = None;
    let mut deletion_at_end = false;
    let mut previous = None;
    let default = ending(text);
    while let Some(Reverse((at, i))) = pending.pop() {
        codec::check(cancel)?;
        if at < norm_pos {
            let line = 1 + source[..at].matches('\n').count();
            return Err(format!(
                "edit {}: overlapping matches near line {line} (edit {}); combine them into one replacement with non-overlapping original text",
                i + 1,
                previous.unwrap_or(i) + 1
            ));
        }
        counts[i] += 1;
        let (old, new) = &patterns[i];
        if counts[i] > edits[i].step.count() {
            return Err(count_error(
                &source,
                old,
                new,
                i + 1,
                edits[i].step.count(),
                counts[i],
                true,
            ));
        }
        let line = || 1 + source[..at].matches('\n').count();
        if first_match.is_none() {
            first_match = Some(line());
        }
        if first_change.is_none()
            && let Some(position) = edits[i].step.position()
            && !edits[i].new.is_empty()
        {
            let anchor_lines = if position == Position::After {
                old.matches('\n').count()
            } else {
                0
            };
            let leading_lines = if new.trim_start_matches(['\r', '\n']).is_empty() {
                0
            } else {
                new.len() - new.trim_start_matches(['\r', '\n']).len()
            };
            first_change = Some(line() + anchor_lines + leading_lines);
        } else if first_change.is_none() && edits[i].step.position().is_none() && old != new {
            let shared = old
                .chars()
                .zip(new.chars())
                .take_while(|(a, b)| a == b)
                .filter(|(a, _)| *a == '\n')
                .count();
            first_change = Some(line() + shared);
            deletion_at_end = at + old.len() == source.len()
                && new.len() < old.len()
                && new.ends_with('\n')
                && old.starts_with(new.as_ref());
        }
        let start = advance(text, raw_pos, at - norm_pos);
        let end = advance(text, start, old.len());
        let matched = &text[start..end];
        let e = match matched.find(['\r', '\n']) {
            Some(p) if matched[p..].starts_with("\r\n") => "\r\n",
            Some(p) if matched.as_bytes()[p] == b'\r' => "\r",
            Some(_) => "\n",
            None => default,
        };
        let position = edits[i].step.position();
        let piece_len = if position.is_none() && old == new {
            matched.len()
        } else {
            new.len()
                .checked_add(new.matches('\n').count().saturating_mul(e.len() - 1))
                .and_then(|n| n.checked_add(if position.is_some() { matched.len() } else { 0 }))
                .ok_or("result exceeds editable size limit")?
        };
        if result
            .len()
            .saturating_add(start - raw_pos)
            .saturating_add(piece_len)
            > MAX_TEXT
        {
            return Err("result exceeds editable size limit".into());
        }
        push_piece(&mut result, &text[raw_pos..start]);
        if position == Some(Position::After) {
            push_piece(&mut result, matched);
        }
        if position.is_none() && old == new {
            push_piece(&mut result, matched);
        } else if e == "\n" {
            push_piece(&mut result, new);
        } else {
            for part in new.split_inclusive('\n') {
                if let Some(prefix) = part.strip_suffix('\n') {
                    push_piece(&mut result, prefix);
                    push_piece(&mut result, e);
                } else {
                    push_piece(&mut result, part);
                }
            }
        }
        if position == Some(Position::Before) {
            push_piece(&mut result, matched);
        }
        if result.len() > MAX_TEXT {
            return Err("result exceeds editable size limit".into());
        }
        raw_pos = end;
        norm_pos = at + old.len();
        previous = Some(i);
        // Search one character after the start so overlapping occurrences are detected.
        let next = at + source[at..].chars().next().unwrap().len_utf8();
        if let Some(offset) = source[next..].find(old.as_ref()) {
            pending.push(Reverse((next + offset, i)));
        }
    }
    for (i, (&found, edit)) in counts.iter().zip(edits).enumerate() {
        if found != edit.step.count() {
            return Err(count_error(
                &source,
                &patterns[i].0,
                &patterns[i].1,
                i + 1,
                edit.step.count(),
                found,
                false,
            ));
        }
    }
    if result.len().saturating_add(text.len() - raw_pos) > MAX_TEXT {
        return Err("result exceeds editable size limit".into());
    }
    push_piece(&mut result, &text[raw_pos..]);
    if result.len() > MAX_TEXT {
        return Err("result exceeds editable size limit".into());
    }
    let mut line = first_change.or(first_match).unwrap_or(1);
    if result.is_empty() {
        line = 1;
    } else if deletion_at_end && result.ends_with(['\r', '\n']) {
        line = line.saturating_sub(1).max(1);
    }
    Ok((result, line))
}

#[cfg(test)]
fn replace_with_line(
    text: &str,
    old: &str,
    new: &str,
    count: usize,
    cancel: &AtomicBool,
) -> Result<(String, usize), String> {
    replace_edits(
        text,
        &[Replacement::new(old, new, Step::Count(count))],
        cancel,
    )
}

#[cfg(test)]
fn replace_text(
    text: &str,
    old: &str,
    new: &str,
    count: usize,
    cancel: &AtomicBool,
) -> Result<String, String> {
    replace_with_line(text, old, new, count, cancel).map(|(text, _)| text)
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    raw: Vec<u8>,
    identity: platform::Identity,
}

#[cfg(windows)]
fn open_parent(path: &Path) -> Result<std::fs::File, String> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFinalPathNameByHandleW,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| format!("cannot open parent directory: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect parent: {e}"))?;
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err("parent is not an ordinary directory".into());
    }
    let mut buf = vec![0u16; 32768];
    // SAFETY: the directory handle and writable UTF-16 buffer remain live.
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err("cannot identify parent path".into());
    }
    let name = String::from_utf16(&buf[..n]).map_err(|_| "invalid parent path")?;
    let name = name.strip_prefix(r"\\?\").ok_or("invalid parent path")?;
    if std::path::Path::new(name) != path {
        return Err("parent path changed".into());
    }
    Ok(file)
}

#[cfg(not(windows))]
fn open_parent(_: &Path) -> Result<std::fs::File, String> {
    Err("secure writing requires Windows".into())
}

fn snapshot(root: &Root, path: &Path) -> Result<Option<Snapshot>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect target: {e}")),
        Ok(_) => {}
    }
    let file = root.open_read(path, path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect target: {e}"))?;
    if !meta.is_file() {
        return Err("target is not a regular file".into());
    }
    if meta.permissions().readonly() {
        return Err("target is read-only".into());
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err("file exceeds editable size limit".into());
    }
    let mut raw = Vec::new();
    let identity = platform::identity(&file)?;
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read target: {e}"))?;
    if raw.len() > MAX_BYTES {
        return Err("file exceeds editable size limit".into());
    }
    Ok(Some(Snapshot { raw, identity }))
}

#[cfg(windows)]
mod platform {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::windows::ffi::OsStrExt;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_TEMPORARY,
        FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FileDispositionInfo,
        GetFileAttributesW, GetFileInformationByHandle, INVALID_FILE_ATTRIBUTES, MoveFileExW,
        ReplaceFileW, SetFileAttributesW, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    fn wide_path(path: &Path) -> Vec<u16> {
        let mut value = std::ffi::OsString::from(r"\\?\");
        if path.as_os_str().to_string_lossy().starts_with(r"\\?\") {
            return wide(path.as_os_str());
        }
        value.push(path);
        wide(&value)
    }
    fn prepare_temp(path: &Path) -> Result<(), String> {
        let name = wide_path(path);
        // SAFETY: name is a live NUL-terminated absolute path to our own temp file.
        let attrs = unsafe { GetFileAttributesW(name.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(format!(
                "cannot inspect temporary file: {}",
                std::io::Error::last_os_error()
            ));
        }
        let attrs = attrs & !FILE_ATTRIBUTE_TEMPORARY;
        let attrs = if attrs == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            attrs
        };
        // SAFETY: only the tool's temporary file is changed, and name remains live.
        if unsafe { SetFileAttributesW(name.as_ptr(), attrs) } == 0 {
            return Err(format!(
                "cannot prepare temporary file: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    pub fn create(
        temp: &Path,
        target: &Path,
        verify: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        prepare_temp(temp)?;
        let src = wide_path(temp);
        let dst = wide_path(target);
        verify()?;
        // SAFETY: both absolute paths are NUL-terminated and live through the call.
        // Zero flags prohibit replacing an existing destination.
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
            return Err(format!(
                "create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[derive(PartialEq, Eq)]
    pub struct Identity(u32, u32, u32);
    pub fn identity(file: &File) -> Result<Identity, String> {
        use std::os::windows::io::AsRawHandle;
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: file owns the live handle. Windows initializes info on success.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(format!(
                "cannot identify target: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the successful call above initialized the entire structure.
        let info = unsafe { info.assume_init() };
        Ok(Identity(
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
    pub fn remove_verified(root: &Root, path: &Path, expected: &Snapshot) -> Result<(), String> {
        use std::os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        };
        // Check the live path against the root before opening for deletion.
        drop(root.open_read(path, path)?);
        let file = std::fs::OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| format!("cannot exclusively verify recovery file: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot inspect recovery file: {e}"))?;
        if !meta.is_file()
            || meta.file_attributes() & 0x400 != 0
            || identity(&file)? != expected.identity
        {
            return Err("concurrent change detected after commit".into());
        }
        let mut raw = Vec::new();
        (&file)
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|e| format!("cannot read recovery file: {e}"))?;
        if raw != expected.raw {
            return Err("concurrent change detected after commit".into());
        }
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the live handle has DELETE access, and info is a valid
        // FILE_DISPOSITION_INFO. Closing the handle completes deletion.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(format!(
                "cannot delete verified recovery file: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    pub struct Lock(HANDLE);
    impl Drop for Lock {
        fn drop(&mut self) {
            // SAFETY: Lock owns the handle and is dropped on the acquiring thread.
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
    pub fn lock(path: &Path, cancel: &AtomicBool) -> Result<Lock, String> {
        let key = format!(
            "Global\\FileTools-{:x}",
            Sha256::digest(path.to_string_lossy().to_lowercase().as_bytes())
        );
        let name = wide(std::ffi::OsStr::new(&key));
        // SAFETY: name is NUL-terminated and lives through the call. Default security is used.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err("cannot acquire write lock".into());
        }
        let start = Instant::now();
        loop {
            if let Err(e) = codec::check(cancel) {
                // SAFETY: this handle was opened above and has not been acquired.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(e);
            }
            // SAFETY: the handle remains open until this wait returns.
            let result = unsafe { WaitForSingleObject(handle, 100) };
            if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
                return Ok(Lock(handle));
            }
            if result != WAIT_TIMEOUT || start.elapsed().as_secs() >= 5 {
                // SAFETY: no mutex ownership was obtained on this path.
                unsafe {
                    CloseHandle(handle);
                }
                return Err("write lock busy; retry".into());
            }
        }
    }
    pub fn replace(
        temp: &Path,
        target: &Path,
        backup: &Path,
        verify: impl FnOnce() -> Result<(), String>,
        before_replace: impl FnOnce(),
    ) -> Result<(), String> {
        prepare_temp(temp)?;
        let src = wide_path(temp);
        let dst = wide_path(target);
        let bak = wide_path(backup);
        verify()?;
        before_replace();
        // SAFETY: all paths are NUL-terminated and live through the call. The backup
        // is inside a newly created private directory.
        let ok = unsafe {
            ReplaceFileW(
                dst.as_ptr(),
                src.as_ptr(),
                bak.as_ptr(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "replace failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Change<'a> {
    Edit {
        edits: &'a [Replacement<'a>],
        dry: bool,
    },
    Write {
        text: &'a str,
    },
}

impl Change<'_> {
    fn kind(self) -> Kind {
        match self {
            Self::Edit { .. } => Kind::Edit,
            Self::Write { .. } => Kind::Write,
        }
    }
}

struct Request<'a> {
    path: &'a str,
    change: Change<'a>,
    rev: Option<&'a str>,
    encoding: Option<&'a str>,
}

#[derive(Debug)]
pub struct Receipt {
    pub text: String,
    pub rev: String,
    pub changed: bool,
    pub dry_run: bool,
    pub line: usize,
    pub warning: Option<String>,
    pub committed_error: Option<String>,
}

fn single_file_receipt(receipt: Receipt) -> Result<Receipt, String> {
    match receipt.committed_error.as_ref() {
        Some(error) => Err(error.clone()),
        None => Ok(receipt),
    }
}

fn new_file_text<'a>(
    change: Change<'a>,
    rev: Option<&str>,
    encoding: Option<&str>,
) -> Result<&'a str, String> {
    let Change::Write { text } = change else {
        return Err("target does not exist".into());
    };
    if rev.is_some() {
        return Err("target does not exist".into());
    }
    if encoding.is_some_and(|e| !e.eq_ignore_ascii_case("utf-8") && !e.eq_ignore_ascii_case("utf8"))
    {
        return Err("new files require UTF-8 encoding".into());
    }
    if text.len() > MAX_BYTES {
        return Err("result exceeds editable size limit".into());
    }
    Ok(text)
}

fn run(root: &Root, request: Request<'_>, cancel: &AtomicBool) -> Result<Receipt, String> {
    run_with(root, request, cancel, || {})
}

fn run_with(
    root: &Root,
    request: Request<'_>,
    cancel: &AtomicBool,
    before_replace: impl FnOnce(),
) -> Result<Receipt, String> {
    let Request {
        path,
        change,
        rev,
        encoding,
    } = request;
    if path.is_empty() || rev.is_some_and(str::is_empty) {
        return Err("invalid path or rev".into());
    }
    match change {
        Change::Edit { edits, .. } => {
            if edits.is_empty() || edits.len() > MAX_EDITS {
                return Err(format!("edits must contain 1 to {MAX_EDITS} items"));
            }
            let (mut old_size, mut new_size) = (0usize, 0usize);
            for (i, edit) in edits.iter().enumerate() {
                if edit.old.is_empty() || edit.step.count() == 0 {
                    return Err(format!(
                        "edit {}: old must be nonempty and count positive",
                        i + 1
                    ));
                }
                old_size = old_size.saturating_add(edit.old.len());
                new_size = new_size.saturating_add(edit.new.len());
                if old_size > MAX_TEXT || new_size > MAX_TEXT {
                    return Err("text exceeds editable size limit".into());
                }
                codec::check_text(edit.old).map_err(|e| format!("edit {}: {e}", i + 1))?;
                codec::check_text(edit.new).map_err(|e| format!("edit {}: {e}", i + 1))?;
            }
        }
        Change::Write { text: t } => {
            if t.len() > MAX_TEXT {
                return Err("text exceeds editable size limit".into());
            }
            codec::check_text(t)?;
        }
    }
    let target = match root.resolve(path, change.kind()) {
        Ok(target) => target,
        Err(error)
            if error == "path does not exist"
                && matches!(change, Change::Write { .. })
                && rev.is_none() =>
        {
            new_file_text(change, rev, encoding)?;
            codec::check(cancel)?;
            root.prepare_new_file(path)?
        }
        Err(error) => return Err(error),
    };
    let parent = target.parent().ok_or("target has no parent")?;
    let parent_handle = open_parent(parent)?;
    let parent_identity = platform::identity(&parent_handle)?;
    let before = snapshot(root, &target)?;
    let mut current_version = None;
    let mut line = 1;
    let raw = match &before {
        None => new_file_text(change, rev, encoding)?.as_bytes().to_vec(),
        Some(data) => {
            if matches!(change, Change::Write { .. }) && rev.is_none() {
                return Err("existing file requires rev".into());
            }
            if let Some(rev) = rev {
                let version = codec::revision(&data.raw);
                if version != rev {
                    return Err("revision conflict; read the file again".into());
                }
                current_version = Some(version);
            }
            let (decoded, format) = codec::decode(&data.raw, encoding)?;
            let utf8_bytes_match = data.raw == decoded.as_bytes()
                || data.raw.strip_prefix(b"\xef\xbb\xbf") == Some(decoded.as_bytes());
            if !utf8_bytes_match && format.encode(&decoded)? != data.raw {
                return Err("original encoding does not round-trip".into());
            }
            let result = match change {
                Change::Edit { edits, .. } => {
                    let (result, first_line) = replace_edits(&decoded, edits, cancel)?;
                    line = first_line;
                    result
                }
                Change::Write { text } => with_ending(text, ending(&decoded)),
            };
            format.encode(&result)?
        }
    };
    if raw.len() > MAX_BYTES {
        return Err("result exceeds editable size limit".into());
    }
    codec::check(cancel)?;
    let version = codec::revision(&raw);
    let count = match change {
        Change::Edit { edits, .. } => {
            let count: usize = edits.iter().map(|e| e.step.count()).sum();
            format!(" count={count}")
        }
        Change::Write { .. } => String::new(),
    };
    if matches!(change, Change::Edit { dry: true, .. }) {
        let current = current_version.unwrap_or_else(|| {
            before
                .as_ref()
                .map(|b| codec::revision(&b.raw))
                .unwrap_or_else(|| "missing".into())
        });
        return Ok(Receipt {
            text: format!("dry run: current={current} proposed={version}{count}"),
            rev: version,
            changed: false,
            dry_run: true,
            line,
            warning: None,
            committed_error: None,
        });
    }
    let _lock = platform::lock(&target, cancel)?;
    let verify = || -> Result<(), String> {
        codec::check(cancel)?;
        if platform::identity(&open_parent(parent)?)? != parent_identity {
            return Err("parent directory changed during write".into());
        }
        if root.resolve(path, change.kind())? != target || snapshot(root, &target)? != before {
            return Err("target changed during write; read the file again".into());
        }
        codec::check(cancel)
    };
    if before.as_ref().is_some_and(|b| b.raw == raw) {
        verify()?;
        return Ok(Receipt {
            text: format!("unchanged rev={version}{count}"),
            rev: version,
            changed: false,
            dry_run: false,
            line,
            warning: None,
            committed_error: None,
        });
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("temporary file failed: {e}"))?;
    tmp.write_all(&raw)
        .map_err(|e| format!("temporary write failed: {e}"))?;
    let (warning, committed_error) = if before.is_none() {
        let temp_path = tmp.into_temp_path();
        platform::create(&temp_path, &target, verify)?;
        (None, None)
    } else {
        let temp_path = tmp.into_temp_path();
        match commit(
            root,
            &temp_path,
            &target,
            before.as_ref().ok_or("missing snapshot")?,
            verify,
            before_replace,
        ) {
            Ok(warning) => (warning, None),
            Err(CommitError::Committed(error)) => (None, Some(error)),
            Err(CommitError::Uncommitted(error)) => return Err(error),
        }
    };
    Ok(Receipt {
        text: format!(
            "saved rev={version}{count}{}",
            warning
                .as_ref()
                .map(|w| format!("; {w}"))
                .unwrap_or_default()
        ),
        rev: version,
        changed: true,
        dry_run: false,
        line,
        warning,
        committed_error,
    })
}

pub fn edit(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    edit_receipt(root, args, cancel).map(|r| r.text)
}

pub(crate) fn edit_group(
    root: &Root,
    path: &str,
    edits: &[Replacement<'_>],
    dry: bool,
    cancel: &AtomicBool,
) -> Result<Receipt, String> {
    run(
        root,
        Request {
            path,
            change: Change::Edit { edits, dry },
            rev: None,
            encoding: None,
        },
        cancel,
    )
}

#[cfg(test)]
pub(crate) fn edit_group_with(
    root: &Root,
    path: &str,
    edits: &[Replacement<'_>],
    dry: bool,
    cancel: &AtomicBool,
    before_replace: impl FnOnce(),
) -> Result<Receipt, String> {
    run_with(
        root,
        Request {
            path,
            change: Change::Edit { edits, dry },
            rev: None,
            encoding: None,
        },
        cancel,
        before_replace,
    )
}

pub fn edit_receipt(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Receipt, String> {
    const INVALID: &str = r#"invalid edit arguments; e.g. {"path":"a","edits":[["x","y",1]]}"#;
    if ["old", "new", "count", "edits", "rev", "encoding"]
        .iter()
        .any(|key| args.get(*key).is_some_and(Value::is_null))
    {
        return Err(INVALID.into());
    }
    let a = Edit::deserialize(args).map_err(|_| INVALID)?;
    let edits = match (a.old, a.new, a.count, a.edits) {
        (Some(old), Some(new), count, None) => vec![Replacement {
            old,
            new,
            step: Step::Count(count.unwrap_or(1)),
        }],
        (None, None, None, Some(edits)) => edits,
        _ => return Err("provide old and new, or edits".into()),
    };
    run(
        root,
        Request {
            path: a.path,
            change: Change::Edit {
                edits: &edits,
                dry: a.dry_run,
            },
            rev: a.rev,
            encoding: a.encoding,
        },
        cancel,
    )
    .and_then(single_file_receipt)
}

pub fn write(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    write_receipt(root, args, cancel).map(|r| r.text)
}

pub fn write_receipt(root: &Root, args: &Value, cancel: &AtomicBool) -> Result<Receipt, String> {
    if ["rev", "encoding"]
        .iter()
        .any(|key| args.get(*key).is_some_and(Value::is_null))
    {
        return Err("invalid write arguments".into());
    }
    let a = WriteArgs::deserialize(args).map_err(|_| "invalid write arguments")?;
    run(
        root,
        Request {
            path: a.path,
            change: Change::Write { text: a.text },
            rev: a.rev,
            encoding: a.encoding,
        },
        cancel,
    )
    .and_then(single_file_receipt)
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    #[derive(PartialEq, Eq)]
    pub struct Identity;
    pub fn identity(_: &File) -> Result<Identity, String> {
        Err("writes require Windows".into())
    }
    pub fn remove_verified(_: &Root, _: &Path, _: &Snapshot) -> Result<(), String> {
        Err("writes require Windows".into())
    }
    pub fn create(
        _: &Path,
        _: &Path,
        _: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        Err("writes require Windows".into())
    }
    pub fn lock(_: &Path, _: &AtomicBool) -> Result<(), String> {
        Err("writes require Windows".into())
    }
    pub fn replace(
        _: &Path,
        _: &Path,
        _: &Path,
        _: impl FnOnce() -> Result<(), String>,
        _: impl FnOnce(),
    ) -> Result<(), String> {
        Err("writes require Windows".into())
    }
}

fn remove_empty_recovery_dir(dir: &Path) -> std::io::Result<()> {
    let mut delay = 5;
    for attempt in 0..=6 {
        match std::fs::remove_dir(dir) {
            Ok(()) => return Ok(()),
            Err(error) => {
                // A deleted file may remain pending until another reader closes.
                // Retry only this exact empty-directory removal.
                let retry = cfg!(windows) && matches!(error.raw_os_error(), Some(145 | 32));
                if !retry || attempt == 6 {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(delay));
                delay *= 2;
            }
        }
    }
    unreachable!()
}

#[derive(Debug)]
enum CommitError {
    Uncommitted(String),
    Committed(String),
}

impl From<String> for CommitError {
    fn from(error: String) -> Self {
        Self::Uncommitted(error)
    }
}

impl From<&str> for CommitError {
    fn from(error: &str) -> Self {
        Self::Uncommitted(error.into())
    }
}

fn commit(
    root: &Root,
    temp: &Path,
    target: &Path,
    expected: &Snapshot,
    verify: impl FnOnce() -> Result<(), String>,
    before_replace: impl FnOnce(),
) -> Result<Option<String>, CommitError> {
    let parent = target.parent().ok_or("target has no parent")?;
    // Keep the directory before calling ReplaceFileW. Its destructor must
    // never recursively remove a possibly displaced user file.
    let dir = tempfile::Builder::new()
        .prefix(".filetools-recovery-")
        .tempdir_in(parent)
        .map_err(|e| format!("recovery directory failed: {e}"))?
        .keep();
    let backup = dir.join("previous");
    let label = root.label(&backup);
    let result = platform::replace(temp, target, &backup, verify, before_replace);
    if let Err(error) = result {
        match std::fs::symlink_metadata(&backup) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_dir(&dir);
                return Err(CommitError::Uncommitted(error));
            }
            _ => {
                return Err(CommitError::Uncommitted(format!(
                    "{error}; recovery file retained at {label}"
                )));
            }
        }
    }
    if let Err(error) = platform::remove_verified(root, &backup, expected) {
        return Err(CommitError::Committed(format!(
            "write committed; {error}; recovery file retained at {label}"
        )));
    }
    Ok(remove_empty_recovery_dir(&dir).err().map(|error| {
        format!(
            "write committed; recovery directory retained at {}: {error}",
            root.label(&dir)
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[cfg(windows)]
    #[test]
    fn explicit_null_write_options_never_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "original").unwrap();
        for key in ["rev", "encoding"] {
            for value in [json!(null), json!(false), json!(42), json!([]), json!({})] {
                let mut edit = json!({"path":"sample.txt","old":"original","new":"changed"});
                edit[key] = value.clone();
                assert!(edit_receipt(&root, &edit, &cancel).is_err(), "{edit}");
                assert_eq!(std::fs::read(&path).unwrap(), b"original");
                let mut write = json!({"path":"new.txt","text":"changed"});
                write[key] = value;
                assert!(write_receipt(&root, &write, &cancel).is_err(), "{write}");
                assert!(!dir.path().join("new.txt").exists());
            }
        }
        let edit = json!({"path":"sample.txt","old":"original","new":"changed"});
        assert!(edit_receipt(&root, &edit, &cancel).unwrap().changed);
        assert_eq!(std::fs::read(&path).unwrap(), b"changed");
    }

    #[test]
    fn edits_preserve_independent_newlines_at_piece_boundaries() {
        let cancel = AtomicBool::new(false);
        let cases = [
            (
                "A\nB\rC",
                "C",
                "\nX",
                Step::Position(Position::Before),
                "A\nB\n\nXC",
                4,
            ),
            ("A\nB\rC", "C", "\nX", Step::Count(1), "A\nB\n\nX", 3),
            (
                "A\nB\rC",
                "C",
                "\nX",
                Step::Position(Position::After),
                "A\nB\nC\nX",
                4,
            ),
            ("A\nB\rX\nC", "X", "", Step::Count(1), "A\nB\n\nC", 3),
            ("A\rB\nC", "A\rB", "X\n", Step::Count(1), "X\n\nC", 1),
            ("A\r\nB\r\nC", "B", "X", Step::Count(1), "A\nX\nC", 2),
        ];
        for (source, old, new, step, expected, line) in cases {
            let (result, actual_line) =
                replace_edits(source, &[Replacement::new(old, new, step)], &cancel).unwrap();
            assert_eq!(
                normalized(&result),
                expected,
                "source={source:?}, result={result:?}"
            );
            assert_eq!(actual_line, line, "source={source:?}, result={result:?}");
        }
        let (result, _) = replace_edits(
            "A\nB\rC",
            &[Replacement::new(
                "C",
                "\nX",
                Step::Position(Position::Before),
            )],
            &cancel,
        )
        .unwrap();
        assert_eq!(result, "A\nB\r\n\nXC");
        let (result, _) = replace_edits(
            "A\r\nB\r\nC",
            &[Replacement::new("B", "X", Step::Count(1))],
            &cancel,
        )
        .unwrap();
        assert_eq!(result, "A\r\nX\r\nC");
    }

    #[test]
    fn edit_failures_help_correct_the_next_attempt() {
        let cancel = AtomicBool::new(false);
        let error = replace_with_line(
            "cancelHours  = 24\n",
            "cancelHours = 24",
            "cancelHours = 48",
            1,
            &cancel,
        )
        .unwrap_err();
        assert!(
            error.contains("whitespace differs at line 1: \"cancelHours  = 24\""),
            "{error}"
        );
        let error = replace_with_line(
            "cancelHours = 48",
            "cancelHours = 24",
            "cancelHours = 48",
            1,
            &cancel,
        )
        .unwrap_err();
        assert!(error.contains("replacement text already exists"), "{error}");
        let edits = [
            Replacement {
                old: "missing one",
                new: "a",
                step: Step::Count(1),
            },
            Replacement {
                old: "missing two",
                new: "b",
                step: Step::Count(1),
            },
        ];
        let error = replace_edits("original", &edits, &cancel).unwrap_err();
        assert!(
            error.contains("edit 1: expected 1 matches, found 0")
                && error.contains("edit 2: expected 1 matches, found 0"),
            "{error}"
        );
        let edits = [
            Replacement {
                old: "abc",
                new: "a",
                step: Step::Count(1),
            },
            Replacement {
                old: "bc",
                new: "b",
                step: Step::Count(1),
            },
        ];
        let error = replace_edits("abc", &edits, &cancel).unwrap_err();
        assert!(
            error.contains("edit 2: overlapping")
                && error.contains("edit 1")
                && error.contains("combine"),
            "{error}"
        );
        let error = replace_with_line("first x\nsecond x", "x", "y", 1, &cancel).unwrap_err();
        assert!(
            error.contains("first ") && error.contains("second "),
            "{error}"
        );
    }

    #[test]
    fn hints_preserve_whitespace_and_bound_long_inputs() {
        let cancel = AtomicBool::new(false);
        let error = replace_with_line(
            "assert.equal(settings.cancelHours , 24);",
            "settings.cancelHours, 24",
            "settings.cancelHours, 48",
            1,
            &cancel,
        )
        .unwrap_err();
        assert!(
            error.contains("whitespace differs")
                && error.contains("assert.equal(settings.cancelHours , 24);"),
            "{error}"
        );
        let error = replace_with_line(
            "cancelHours  = 24\ncancelHours   = 24",
            "cancelHours = 24",
            "new",
            1,
            &cancel,
        )
        .unwrap_err();
        assert!(!error.contains("whitespace differs"), "{error}");
        let error = replace_with_line("a  = 1", "a =  1", "new", 1, &cancel).unwrap_err();
        assert!(!error.contains("whitespace differs"), "{error}");
        let error =
            replace_with_line("取消　= 24  ", "取消 = 24", "取消 = 48", 1, &cancel).unwrap_err();
        assert!(error.contains("\"取消　= 24  \""), "{error}");
        let error = replace_with_line("值 = \"甲\\乙\"  ", "值  = \"甲\\乙\"", "新值", 1, &cancel)
            .unwrap_err();
        let encoded = serde_json::to_string("值 = \"甲\\乙\"  ").unwrap();
        assert!(error.contains(&encoded), "{error}");
        let line = format!("取消{} = 24", "长".repeat(150));
        let old = format!("取消{}  = 24", "长".repeat(150));
        let error = replace_with_line(&line, &old, "new", 1, &cancel).unwrap_err();
        assert!(!error.contains("whitespace differs"), "{error}");
        let line = format!("{} = 24", "长".repeat(110));
        let old = format!("{}  = 24", "长".repeat(110));
        let error = replace_with_line(&line, &old, "new", 1, &cancel).unwrap_err();
        assert!(!error.contains("whitespace differs"), "{error}");
        let line = format!("cancelHours = 24{}", " ".repeat(120));
        let error = replace_with_line(&line, "cancelHours  = 24", "new", 1, &cancel).unwrap_err();
        assert!(
            error.contains("whitespace differs") && error.contains("\"…"),
            "{error}"
        );
        let error = replace_with_line(
            &format!("{}x\n{}x", "a".repeat(100), "b".repeat(100)),
            "x",
            "y",
            1,
            &cancel,
        )
        .unwrap_err();
        assert!(error.contains("…") && error.contains("\"x\""), "{error}");
        let source = "普通内容\n".repeat(100_000);
        let edits: Vec<_> = (0..64)
            .map(|_| Replacement {
                old: "不存在",
                new: "修改",
                step: Step::Count(1),
            })
            .collect();
        let error = replace_edits(&source, &edits, &cancel).unwrap_err();
        assert!(
            error.starts_with("file unchanged;")
                && error.contains("other missing edits:")
                && error.len() < 1024,
            "{error}"
        );
    }

    #[test]
    fn multiple_edits_use_original_text_and_report_first_change() {
        let cancel = AtomicBool::new(false);
        let edits = [
            Replacement {
                old: "乙",
                new: "丙",
                step: Step::Count(1),
            },
            Replacement {
                old: "甲\n",
                new: "甲\n",
                step: Step::Count(1),
            },
            Replacement {
                old: "丙",
                new: "丁",
                step: Step::Count(1),
            },
        ];
        let (result, line) = replace_edits("甲\r\n乙\r丙\n", &edits, &cancel).unwrap();
        assert_eq!(result, "甲\r\n丙\r丁\n");
        assert_eq!(line, 2);
        let overlap = [
            Replacement {
                old: "abc",
                new: "x",
                step: Step::Count(1),
            },
            Replacement {
                old: "bc",
                new: "y",
                step: Step::Count(1),
            },
        ];
        assert!(
            replace_edits("abc", &overlap, &cancel)
                .unwrap_err()
                .contains("edit 2: overlapping")
        );
        let missing = [
            Replacement {
                old: "a",
                new: "b",
                step: Step::Count(1),
            },
            Replacement {
                old: "z",
                new: "c",
                step: Step::Count(1),
            },
        ];
        assert!(
            replace_edits("a", &missing, &cancel)
                .unwrap_err()
                .contains("edit 2: expected")
        );
    }

    #[test]
    fn edit_errors_show_original_line_locations() {
        let cancel = AtomicBool::new(false);
        let error = replace_with_line("x\r\nx\rx\nx\nx\nx\n", "x", "y", 1, &cancel).unwrap_err();
        assert!(
            error.contains("found 2 or more at lines 1,2,3,4,5"),
            "{error}"
        );
        let error = replace_with_line("a\nx\nx", "x", "y", 3, &cancel).unwrap_err();
        assert!(error.contains("found 2 at lines 2,3"), "{error}");
        let edits = [
            Replacement {
                old: "abc",
                new: "x",
                step: Step::Count(1),
            },
            Replacement {
                old: "bc",
                new: "y",
                step: Step::Count(1),
            },
        ];
        let error = replace_edits("a\r\nabc", &edits, &cancel).unwrap_err();
        assert!(
            error.contains("edit 2: overlapping matches near line 2"),
            "{error}"
        );
    }

    #[test]
    fn replacement_reports_first_changed_logical_line() {
        let cancel = AtomicBool::new(false);
        let (result, line) =
            replace_with_line("序\r\n甲\r乙\n尾", "甲\n乙", "甲\n丙", 1, &cancel).unwrap();
        assert_eq!(result, "序\r\n甲\r丙\n尾");
        assert_eq!(line, 3);
        assert_eq!(
            replace_with_line("甲\n乙\n", "乙\n", "", 1, &cancel)
                .unwrap()
                .1,
            2
        );
        assert_eq!(
            replace_with_line("甲\r\n乙", "乙", "乙", 1, &cancel)
                .unwrap()
                .1,
            2
        );
    }

    #[cfg(windows)]
    #[test]
    fn nested_write_validates_before_creating_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let path = dir.path().join("nested").join("sample.txt");
        let mut args = json!({"path":"nested/sample.txt","text":"hello","encoding":"gbk"});
        assert!(write_receipt(&root, &args, &cancel).is_err());
        assert!(!path.parent().unwrap().exists());
        args.as_object_mut().unwrap().remove("encoding");
        args["rev"] = json!("stale");
        assert!(write_receipt(&root, &args, &cancel).is_err());
        assert!(!path.parent().unwrap().exists());
        args.as_object_mut().unwrap().remove("rev");
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(write_receipt(&root, &args, &cancel).is_err());
        assert!(!path.parent().unwrap().exists());
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        let created = write_receipt(&root, &args, &cancel).unwrap();
        assert!(created.text.starts_with("saved rev="));
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        args["rev"] = json!(created.rev);
        args["text"] = json!("world");
        let updated = write_receipt(&root, &args, &cancel).unwrap();
        assert!(updated.text.starts_with("saved rev="));
        assert_eq!(std::fs::read(path).unwrap(), b"world");
    }

    #[cfg(windows)]
    #[test]
    fn multi_edit_receipts_and_failures_are_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "甲\r\n乙\r丙\n").unwrap();
        let rev = codec::revision(&std::fs::read(&path).unwrap());
        let mut args = json!({"path":"sample.txt","rev":rev,"edits":[
            ["丙","丁"],["乙","丙"]
        ],"dry_run":true});
        let proposed = edit_receipt(&root, &args, &cancel).unwrap();
        assert!(proposed.dry_run && !proposed.changed);
        assert_eq!(proposed.line, 2);
        assert!(proposed.text.contains("count=2"));
        assert_eq!(std::fs::read(&path).unwrap(), "甲\r\n乙\r丙\n".as_bytes());
        args["dry_run"] = json!(false);
        args["edits"][1] = json!(["乙", "丙", 2]);
        assert!(
            edit_receipt(&root, &args, &cancel)
                .unwrap_err()
                .contains("edit 2")
        );
        assert_eq!(std::fs::read(&path).unwrap(), "甲\r\n乙\r丙\n".as_bytes());
        args["edits"][1] = json!(["乙", "丙"]);
        let committed = edit_receipt(&root, &args, &cancel).unwrap();
        assert!(committed.changed && !committed.dry_run);
        assert_eq!(committed.rev, proposed.rev);
        assert_eq!(std::fs::read(&path).unwrap(), "甲\r\n丙\r丁\n".as_bytes());
        assert!(edit_receipt(&root, &args, &cancel).is_err());
        args["old"] = json!("甲");
        assert!(edit_receipt(&root, &args, &cancel).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn receipts_describe_committed_and_proposed_versions() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let path = dir.path().join("sample.txt");
        let initial = "序\r\n甲\r\n乙";
        let created = write_receipt(
            &root,
            &json!({"path":"sample.txt", "text":initial}),
            &cancel,
        )
        .unwrap();
        assert!(created.changed && !created.dry_run);
        assert_eq!(created.line, 1);
        assert_eq!(created.rev, codec::revision(initial.as_bytes()));
        let args = json!({"path":"sample.txt", "old":"甲\n乙", "new":"甲\n丙", "rev":created.rev});
        let mut dry = args.clone();
        dry["dry_run"] = json!(true);
        let proposed = edit_receipt(&root, &dry, &cancel).unwrap();
        assert!(!proposed.changed && proposed.dry_run);
        assert_eq!(proposed.line, 3);
        assert_eq!(std::fs::read(&path).unwrap(), initial.as_bytes());
        let committed = edit_receipt(&root, &args, &cancel).unwrap();
        assert!(committed.changed && !committed.dry_run);
        assert_eq!(committed.line, 3);
        assert_eq!(committed.rev, proposed.rev);
        assert_eq!(
            committed.rev,
            codec::revision(&std::fs::read(&path).unwrap())
        );
        assert!(edit_receipt(&root, &args, &cancel).is_err());
        let unchanged = edit_receipt(
            &root,
            &json!({"path":"sample.txt", "old":"丙", "new":"丙", "rev":committed.rev}),
            &cancel,
        )
        .unwrap();
        assert!(!unchanged.changed && !unchanged.dry_run);
        assert_eq!(unchanged.rev, committed.rev);
        let unchanged_write = write_receipt(
            &root,
            &json!({"path":"sample.txt", "text":"序\n甲\n丙", "rev":committed.rev}),
            &cancel,
        )
        .unwrap();
        assert!(!unchanged_write.changed);
        assert_eq!(unchanged_write.rev, committed.rev);
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            edit_receipt(
                &root,
                &json!({"path":"sample.txt", "old":"丙", "new":"丁"}),
                &cancel
            )
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn writes_and_edits_other_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let other = dir.path().join("other");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&other).unwrap();
        let root = Root::new(&project, false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        write(
            &root,
            &json!({"path":"../other/new.txt","text":"first"}),
            &cancel,
        )
        .unwrap();
        let file = other.join("new.txt");
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        edit(
            &root,
            &json!({"path":file.to_str().unwrap(),"old":"first","new":"second"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert!(
            edit(
                &root,
                &json!({"path":file.to_str().unwrap(),"old":"second","new":"bad","rev":"invalid"}),
                &cancel
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        let readonly =
            Root::new(&project, false, BTreeMap::from([("other".into(), other)])).unwrap();
        assert!(
            edit(
                &readonly,
                &json!({"path":file.to_str().unwrap(),"old":"second","new":"bad"}),
                &cancel
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
    }

    #[cfg(windows)]
    #[test]
    fn recovery_directory_waits_for_pending_reader_without_deleting_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let recovery = dir.path().join("recovery");
        std::fs::create_dir(&recovery).unwrap();
        std::fs::write(recovery.join("previous"), b"original").unwrap();
        let path = root.resolve("recovery/previous", Kind::Edit).unwrap();
        let expected = snapshot(&root, &path).unwrap().unwrap();
        let reader = std::fs::File::open(&path).unwrap();
        platform::remove_verified(&root, &path, &expected).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            receive.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            drop(reader);
        });
        send.send(()).unwrap();
        remove_empty_recovery_dir(&recovery).unwrap();
        release.join().unwrap();
        assert!(!recovery.exists());

        std::fs::create_dir(&recovery).unwrap();
        std::fs::write(recovery.join("unrelated"), b"keep").unwrap();
        assert!(remove_empty_recovery_dir(&recovery).is_err());
        assert_eq!(std::fs::read(recovery.join("unrelated")).unwrap(), b"keep");
    }

    #[cfg(windows)]
    #[test]
    fn persisted_files_clear_temporary_attribute() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_TEMPORARY,
        };
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let file = dir.path().join("created.txt");
        write(
            &root,
            &json!({"path":"created.txt","text":"first"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().file_attributes() & FILE_ATTRIBUTE_TEMPORARY,
            0
        );
        edit(
            &root,
            &json!({"path":"created.txt","old":"first","new":"second"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert_eq!(
            std::fs::metadata(&file).unwrap().file_attributes() & FILE_ATTRIBUTE_TEMPORARY,
            0
        );

        let hidden = dir.path().join("hidden.txt");
        let mut handle = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(&hidden)
            .unwrap();
        handle.write_all(b"first").unwrap();
        drop(handle);
        edit(
            &root,
            &json!({"path":"hidden.txt","old":"first","new":"second"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&hidden).unwrap(), b"second");
        assert_ne!(
            std::fs::metadata(&hidden).unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN,
            0
        );
        let original_permissions = std::fs::metadata(&hidden).unwrap().permissions();
        let mut permissions = original_permissions.clone();
        permissions.set_readonly(true);
        std::fs::set_permissions(&hidden, permissions).unwrap();
        assert_ne!(
            std::fs::metadata(&hidden).unwrap().file_attributes() & FILE_ATTRIBUTE_READONLY,
            0
        );
        assert!(
            edit(
                &root,
                &json!({"path":"hidden.txt","old":"second","new":"bad"}),
                &cancel
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&hidden).unwrap(), b"second");
        std::fs::set_permissions(&hidden, original_permissions).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn recovery_cleanup_refuses_live_writer() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        std::fs::write(dir.path().join("previous"), b"original").unwrap();
        let path = root.resolve("previous", Kind::Edit).unwrap();
        let expected = snapshot(&root, &path).unwrap().unwrap();
        let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(platform::remove_verified(&root, &path, &expected).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        drop(writer);
        platform::remove_verified(&root, &path, &expected).unwrap();
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_edits_and_rejected_commit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, b"old").unwrap();
        let rev = codec::revision(b"old");
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = ["one", "two"]
                .into_iter()
                .map(|new| {
                    let barrier = &barrier;
                    let dir = &dir;
                    let rev = &rev;
                    scope.spawn(move || {
                        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
                        barrier.wait();
                        edit(
                            &root,
                            &json!({"path":"sample.txt","old":"old","new":new,"rev":rev}),
                            &AtomicBool::new(false),
                        )
                        .is_ok()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|&&ok| ok).count(), 1);
        let saved = std::fs::read(&file).unwrap();
        let tmp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::fs::write(tmp.path(), b"replacement").unwrap();
        let result = platform::replace(
            tmp.path(),
            &file,
            &dir.path().join("unused"),
            || Err("changed".into()),
            || {},
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), saved);
    }

    #[cfg(windows)]
    #[test]
    fn external_save_at_commit_preserves_displaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let target = dir.path().join("sample.txt");
        std::fs::write(&target, b"original").unwrap();
        let target = root.resolve("sample.txt", Kind::Edit).unwrap();
        let expected = snapshot(&root, &target).unwrap().unwrap();
        let tmp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::fs::write(tmp.path(), b"our edit").unwrap();
        let tmp = tmp.into_temp_path();
        let external = dir.path().join("external");
        let result = commit(
            &root,
            &tmp,
            &target,
            &expected,
            || Ok(()),
            || {
                std::fs::write(&external, b"external save").unwrap();
                std::fs::rename(&external, &target).unwrap();
            },
        );
        let CommitError::Committed(error) = result.unwrap_err() else {
            panic!("expected committed error");
        };
        assert!(error.contains("recovery file retained"));
        let recovery = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.is_dir())
            .unwrap()
            .join("previous");
        assert_eq!(std::fs::read(recovery).unwrap(), b"external save");
        assert_eq!(std::fs::read(target).unwrap(), b"our edit");
    }

    #[cfg(windows)]
    #[test]
    fn new_encoding_and_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(
            write(
                &root,
                &json!({"path":"bad.txt","text":"hello","encoding":"gbk"}),
                &cancel
            )
            .is_err()
        );
        assert!(!dir.path().join("bad.txt").exists());
        let relative = format!(
            "{}/{}/{}/{}/file.txt",
            "a".repeat(75),
            "b".repeat(75),
            "c".repeat(75),
            "d".repeat(75)
        );
        let target = dir.path().join(&relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        write(
            &root,
            &json!({"path":relative,"text":"old","encoding":"utf-8"}),
            &cancel,
        )
        .unwrap();
        edit(
            &root,
            &json!({"path":relative,"old":"old","new":"new"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"new");
    }

    #[test]
    fn matching_preserves_mixed_endings_and_unicode() {
        let cancel = AtomicBool::new(false);
        assert!(replace_text("a\rb\na\nb", "a\nb", "x\ny", 1, &cancel).is_err());
        assert_eq!(
            replace_text("a\rb\na\nb", "a\nb", "x\ny", 2, &cancel).unwrap(),
            "x\ry\nx\ny"
        );
        assert_eq!(
            replace_text("前\r\n你好\r后", "你好\n后", "朋友\n末", 1, &cancel).unwrap(),
            "前\r\n朋友\r末"
        );
        for (s, old) in [("aaa", "aa"), ("a\na\na", "a\na")] {
            for count in [1, 2] {
                assert!(
                    replace_text(s, old, "x", count, &cancel)
                        .unwrap_err()
                        .contains("overlapping")
                );
            }
        }
    }

    #[test]
    fn insertion_uses_normalized_anchor_and_preserves_original_endings() {
        let cancel = AtomicBool::new(false);
        let source = "甲\r\n乙\n丙\r丁";
        let args = serde_json::json!([
            ["甲\r\n乙", "前\n", "before"],
            ["丙\r丁", "\r\n尾", "after"]
        ]);
        let edits = Vec::<Replacement<'_>>::deserialize(&args).unwrap();
        let (result, line) = replace_edits(source, &edits, &cancel).unwrap();
        assert_eq!(result, "前\r\n甲\r\n乙\n丙\r丁\r尾");
        assert_eq!(line, 1);
        let args = serde_json::json!(["乙", "\n新增", "after"]);
        let after = Replacement::deserialize(&args).unwrap();
        let (result, line) = replace_edits(source, &[after], &cancel).unwrap();
        assert_eq!(result, "甲\r\n乙\r\n新增\n丙\r丁");
        assert_eq!(line, 3);
        let overlap: Replacement<'_> = serde_json::from_str(r#"["aa","X","before"]"#).unwrap();
        assert!(replace_edits("aaa", &[overlap], &cancel).is_err());
        let args = serde_json::json!(["甲\n乙", "X", "before"]);
        let insertion = Replacement::deserialize(&args).unwrap();
        assert_eq!(
            replace_edits(source, &[insertion], &cancel).unwrap().0,
            "X甲\r\n乙\n丙\r丁"
        );
        assert!(serde_json::from_str::<Replacement<'_>>(r#"["a","b","1"]"#).is_err());
    }

    #[test]
    fn long_literals_and_repetitions() {
        let cancel = AtomicBool::new(false);
        let literal = "ab".repeat(32768) + "Z";
        let input = literal.clone() + "\r\nend";
        assert_eq!(
            replace_text(&input, &literal, "done", 1, &cancel).unwrap(),
            "done\r\nend"
        );
        assert_eq!(
            replace_text(&"x,".repeat(1_000_000), "x,", "y,", 1_000_000, &cancel).unwrap(),
            "y,".repeat(1_000_000)
        );
        let huge = "a".repeat(MAX_BYTES - 1) + "Z";
        assert_eq!(replace_text(&huge, &huge, "x", 1, &cancel).unwrap(), "x");
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(replace_text("a", "a", "b", 1, &cancel).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn write_edit_versions_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        let file = dir.path().join("sample.txt");
        write(&root, &json!({"path":"sample.txt","text":"first"}), &cancel).unwrap();
        let rev = codec::revision(b"first");
        assert!(write(&root, &json!({"path":"sample.txt","text":"bad"}), &cancel).is_err());
        write(
            &root,
            &json!({"path":"sample.txt","text":"second","rev":rev}),
            &cancel,
        )
        .unwrap();
        assert!(
            write(
                &root,
                &json!({"path":"sample.txt","text":"bad","rev":rev}),
                &cancel
            )
            .is_err()
        );
        std::fs::write(&file, b"\xef\xbb\xbfa\r\nb\nc").unwrap();
        edit(
            &root,
            &json!({"path":"sample.txt","old":"b\nc","new":"B\nC"}),
            &cancel,
        )
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"\xef\xbb\xbfa\r\nB\nC");
        let result = edit(
            &root,
            &json!({"path":"sample.txt","old":"B","new":"Z","dry_run":true}),
            &cancel,
        )
        .unwrap();
        assert!(result.contains("current=") && result.contains("proposed="));
        assert_eq!(std::fs::read(&file).unwrap(), b"\xef\xbb\xbfa\r\nB\nC");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

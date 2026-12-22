use crate::{codec, fsroot::Root};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::Read,
    path::Path,
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

fn millis(t: SystemTime) -> Result<i64, String> {
    let value = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_millis()).map_err(|_| "invalid modification time")?,
        Err(e) => -i128::try_from(e.duration().as_nanos().div_ceil(1_000_000))
            .map_err(|_| "invalid modification time")?,
    };
    i64::try_from(value).map_err(|_| "invalid modification time".into())
}

fn modified(m: &Metadata) -> Result<SystemTime, String> {
    m.modified()
        .map_err(|_| "cannot inspect modification time".into())
}

pub fn info(path: &str, m: &Metadata) -> Result<Value, String> {
    let kind = if m.is_file() {
        "file"
    } else if m.is_dir() {
        "dir"
    } else {
        return Err("unexpected file type".into());
    };
    let mut item = json!({"path":path,"kind":kind,"mtime_ms":millis(modified(m)?)?});
    if m.is_file() {
        item["bytes"] = m.len().into();
    }
    Ok(item)
}

#[cfg(windows)]
fn identity(file: &File) -> Result<(u32, u32, u32), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the live file handle and output buffer are valid.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, info.as_mut_ptr()) } == 0 {
        return Err("cannot identify file".into());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn hash(root: &Root, path: &Path, cancel: &AtomicBool) -> Result<(Metadata, String), String> {
    let mut file = root.open_read(path, path)?;
    let before = file.metadata().map_err(|_| "cannot inspect file")?;
    if !before.is_file() {
        return Err("sha256 requires a regular file".into());
    }
    let time = modified(&before)?;
    #[cfg(windows)]
    let id = identity(&file)?;
    let digest = hash_bytes(&mut file, before.len(), cancel)?;
    codec::check(cancel)?;
    let after = file.metadata().map_err(|_| "cannot inspect file")?;
    if after.len() != before.len() || modified(&after)? != time {
        return Err("file changed while hashing".into());
    }
    let live = root.open_read(path, path)?;
    let current = live.metadata().map_err(|_| "cannot inspect file")?;
    if current.len() != before.len() || modified(&current)? != time {
        return Err("file changed while hashing".into());
    }
    #[cfg(windows)]
    if identity(&live)? != id {
        return Err("file changed while hashing".into());
    }
    Ok((before, digest))
}

fn hash_bytes(file: &mut impl Read, expected: u64, cancel: &AtomicBool) -> Result<String, String> {
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    let mut bytes = 0u64;
    loop {
        codec::check(cancel)?;
        let limit = expected
            .saturating_sub(bytes)
            .saturating_add(1)
            .min(buffer.len() as u64) as usize;
        let n = file
            .read(&mut buffer[..limit])
            .map_err(|_| "cannot read file")?;
        if n == 0 {
            break;
        }
        bytes = bytes.checked_add(n as u64).ok_or("file size overflow")?;
        if bytes > expected {
            return Err("file changed while hashing".into());
        }
        digest.update(&buffer[..n]);
    }
    if bytes != expected {
        return Err("file changed while hashing".into());
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn item(root: &Root, path: &str, cancel: &AtomicBool) -> Result<Value, String> {
    codec::check(cancel)?;
    let Some((_, metadata)) = root.resolve_entry_optional(path)? else {
        return Ok(json!({"path":path,"kind":"missing"}));
    };
    info(path, &metadata)
}

pub fn read(root: &Root, args: &Value, sha256: bool, cancel: &AtomicBool) -> Result<Value, String> {
    let obj = args.as_object().ok_or("invalid metadata arguments")?;
    if obj
        .keys()
        .any(|key| !matches!(key.as_str(), "files" | "offset"))
    {
        return Err("metadata accepts only files and offset".into());
    }
    let files = obj
        .get("files")
        .and_then(Value::as_array)
        .ok_or("invalid files")?;
    if files.is_empty() {
        return Err("files must be nonempty".into());
    }
    let offset = match obj.get("offset") {
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("invalid offset")?,
        None => 0,
    };
    if offset > files.len() {
        return Err("invalid offset".into());
    }
    let mut resolved = Vec::new();
    let items = files.iter().skip(offset).map(|v| {
        let path = v
            .as_str()
            .or_else(|| {
                v.as_object()
                    .filter(|o| o.len() == 1)
                    .and_then(|o| o.get("path"))
                    .and_then(Value::as_str)
            })
            .ok_or("invalid path entry")?;
        // A SHA-256 digest has a fixed serialized width. Inspect metadata first
        // so the next page's file is never hashed just to measure its size.
        let mut value = if sha256 {
            codec::check(cancel)?;
            let Some((real, metadata)) = root.resolve_entry_optional(path)? else {
                return Err("sha256 requires an existing regular file".into());
            };
            if !metadata.is_file() {
                return Err("sha256 requires an existing regular file".into());
            }
            resolved.push(real);
            info(path, &metadata)?
        } else {
            item(root, path, cancel)?
        };
        if sha256 {
            value["sha256"] = "0".repeat(64).into();
        }
        Ok(value)
    });
    let mut result = page(items, offset, None)?;
    if sha256 {
        for (value, real) in result["items"]
            .as_array_mut()
            .expect("page items")
            .iter_mut()
            .zip(resolved)
        {
            let path = value["path"].as_str().expect("item path");
            let (metadata, digest) = hash(root, &real, cancel)?;
            *value = info(path, &metadata)?;
            value["sha256"] = digest.into();
        }
    }
    bounded(result)
}

// The lazy iterator estimates SHA-256 size with a fixed-width placeholder.
// Hashing occurs only after the page has been selected.
// `next` continues a search window when the window itself fits in the response.
pub fn page(
    items: impl ExactSizeIterator<Item = Result<Value, String>>,
    offset: usize,
    next: Option<usize>,
) -> Result<Value, String> {
    let count = items.len();
    let mut output = Vec::new();
    let mut bytes = 0usize;
    for (i, item) in items.enumerate() {
        let item = item?;
        let size = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        let candidate_bytes = bytes
            .saturating_add(size)
            .saturating_add(usize::from(!output.is_empty()));
        let following = if i + 1 < count {
            Some(offset.saturating_add(i + 1))
        } else {
            next
        };
        let mut envelope = json!({"items":[]});
        if let Some(n) = following {
            envelope["next"] = n.into();
        }
        let overhead = serde_json::to_vec(&envelope)
            .map_err(|e| e.to_string())?
            .len();
        if candidate_bytes.saturating_add(overhead) > codec::REPLY_BYTES {
            if output.is_empty() {
                return Err(
                    "metadata item exceeds response limit; use a shorter relative path".into(),
                );
            }
            return bounded(json!({"items":output,"next":offset.saturating_add(i)}));
        }
        bytes = candidate_bytes;
        output.push(item);
    }
    let mut result = json!({"items":output});
    if let Some(n) = next {
        result["next"] = n.into();
    }
    bounded(result)
}

pub fn bounded(value: Value) -> Result<Value, String> {
    if serde_json::to_vec(&value).map_err(|e| e.to_string())?.len() > codec::REPLY_BYTES {
        return Err("metadata exceeds response limit; request fewer paths".into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs, io::Cursor, time::Duration};

    #[test]
    fn metadata_pages_preserve_duplicates_order_and_absolute_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), b"abc").unwrap();
        let short = vec!["a"; 70];
        let page = read(&root, &json!({"files":short}), true, &cancel).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 70);
        assert!(page.get("next").is_none());
        let paths: Vec<_> = (0..300)
            .map(|i| {
                if i % 2 == 0 {
                    "缺".repeat(35)
                } else {
                    "a".into()
                }
            })
            .collect();
        let mut offset = 0;
        let mut seen = Vec::new();
        loop {
            let page = read(
                &root,
                &json!({"files":paths,"offset":offset}),
                false,
                &cancel,
            )
            .unwrap();
            seen.extend(
                page["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v["path"].as_str().unwrap().to_owned()),
            );
            match page["next"].as_u64() {
                Some(n) => {
                    assert_eq!(n as usize, seen.len());
                    assert!(n as usize > offset);
                    offset = n as usize;
                }
                None => break,
            }
        }
        assert_eq!(seen, paths);
        assert!(read(&root, &json!({"files":["a"],"offset":2}), false, &cancel).is_err());
        let too_large = std::iter::once(Ok(json!({"path":"x".repeat(codec::REPLY_BYTES)})));
        assert!(
            super::page(too_large, 0, None)
                .unwrap_err()
                .contains("exceeds response limit")
        );
    }

    #[test]
    fn metadata_is_strict_and_missing_only_for_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), [0, 255, 1]).unwrap();
        fs::create_dir(dir.path().join("dir")).unwrap();
        let result = read(
            &root,
            &json!({"files":["a",{"path":"dir"},"missing","target/release/app.exe"]}),
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(result["items"][0]["kind"], "file");
        assert_eq!(result["items"][0]["bytes"], 3);
        assert!(result["items"][0]["mtime_ms"].is_i64());
        assert_eq!(result["items"][1]["kind"], "dir");
        assert!(result["items"][1].get("bytes").is_none());
        assert_eq!(
            result["items"][2],
            json!({"path":"missing","kind":"missing"})
        );
        assert_eq!(result["items"][3]["kind"], "missing");
        for args in [
            json!({"files":["a/child"]}),
            json!({"files":["NUL"]}),
            json!({"files":[{"path":"a","start":1}]}),
            json!({"files":["a"],"numbers":true}),
            json!({"files":[]}),
        ] {
            assert!(read(&root, &args, false, &cancel).is_err(), "{args}");
        }
        assert!(read(&root, &json!({"files":["a","missing"]}), true, &cancel).is_err());
        assert!(read(&root, &json!({"files":["dir"]}), true, &cancel).is_err());
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(read(&root, &json!({"files":["a"]}), false, &cancel).is_err());
        assert!(bounded(json!({"x":"x".repeat(codec::REPLY_BYTES)})).is_err());
    }

    #[test]
    fn milliseconds_floor_before_epoch_and_hash_stops_at_initial_length() {
        assert_eq!(millis(UNIX_EPOCH - Duration::from_nanos(100)).unwrap(), -1);
        assert_eq!(millis(UNIX_EPOCH - Duration::from_millis(1)).unwrap(), -1);
        assert_eq!(
            millis(UNIX_EPOCH - Duration::from_nanos(1_000_100)).unwrap(),
            -2
        );
        assert_eq!(
            millis(UNIX_EPOCH + Duration::from_nanos(999_999)).unwrap(),
            0
        );
        let cancel = AtomicBool::new(false);
        let mut growing = Cursor::new(vec![42; 100]);
        assert!(hash_bytes(&mut growing, 3, &cancel).is_err());
        assert_eq!(growing.position(), 4);
        assert!(hash_bytes(&mut Cursor::new(b"a"), 2, &cancel).is_err());
        assert!(hash_bytes(&mut Cursor::new(b"abc"), 3, &cancel).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn sha256_uses_raw_bytes_and_returns_no_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        let cancel = AtomicBool::new(false);
        fs::write(dir.path().join("a"), b"abc").unwrap();
        let result = read(&root, &json!({"files":["a"]}), true, &cancel).unwrap();
        assert_eq!(
            result["items"][0]["sha256"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(result["items"][0].get("rev").is_none());
        fs::write(dir.path().join("a"), [0, 255, 1]).unwrap();
        let binary = read(&root, &json!({"files":["a"]}), true, &cancel).unwrap();
        assert_eq!(
            binary["items"][0]["sha256"],
            format!("{:x}", Sha256::digest([0, 255, 1]))
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_are_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), true, BTreeMap::new()).unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join("link")).unwrap();
        assert!(item(&root, "link", &AtomicBool::new(false)).is_err());
    }
}

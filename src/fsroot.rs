use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    File,
    Entry,
    Edit,
    Write,
}

pub struct Root {
    pub base: PathBuf,
    pub read_only: bool,
    pub aliases: BTreeMap<String, PathBuf>,
}

pub(crate) fn inside(base: &Path, p: &Path) -> bool {
    if p.starts_with(base) {
        return true;
    }
    let mut parts = p.components();
    base.components().all(|b| {
        parts.next().is_some_and(|p| {
            if cfg!(windows) {
                let b = b.as_os_str().to_string_lossy();
                let p = p.as_os_str().to_string_lossy();
                b.eq_ignore_ascii_case(&p)
                    || (!b.is_ascii() && b.to_lowercase() == p.to_lowercase())
            } else {
                b == p
            }
        })
    })
}

fn canonical(p: &Path) -> Result<PathBuf, String> {
    let p = fs::canonicalize(p).map_err(|_| "cannot resolve path".to_string())?;
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(t) = s.strip_prefix(r"\\?\") {
            if t.starts_with("UNC\\") {
                return Err("network paths forbidden".into());
            }
            return Ok(PathBuf::from(t));
        }
    }
    Ok(p)
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    inside(a, b) && a.components().count() == b.components().count()
}

pub(crate) fn canonical_without_links(path: &Path) -> Result<PathBuf, String> {
    let real = canonical(path)?;
    if !same_path(path, &real) {
        return Err("links and junctions forbidden".into());
    }
    Ok(real)
}

fn local_drive(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err("absolute local path required".into());
        };
        let std::path::Prefix::Disk(letter) = prefix.kind() else {
            return Err("device or network path forbidden".into());
        };
        let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
        // SAFETY: root is a NUL-terminated UTF-16 drive root.
        if unsafe { GetDriveTypeW(root.as_ptr()) } == 4 {
            return Err("network paths forbidden".into());
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

pub fn check_path(s: &str) -> Result<(), String> {
    let mut units = 0usize;
    for c in s.chars() {
        units += c.len_utf16();
        if units > 32_767 {
            return Err("path exceeds 32767 UTF-16 units".into());
        }
    }
    Ok(())
}

pub(crate) fn validate(p: &Path) -> Result<(), String> {
    let s = p.to_str().ok_or("invalid path")?;
    check_path(s)?;
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err("invalid path".into());
    }
    let norm = s.replace('\\', "/");
    if norm.starts_with("//") || norm.starts_with("/??/") {
        return Err("device or network path forbidden".into());
    }
    #[cfg(not(windows))]
    if s.contains('\\') {
        return Err("invalid path".into());
    }
    #[cfg(windows)]
    if p.has_root() && !p.is_absolute() {
        return Err("root-relative path forbidden".into());
    }
    #[cfg(windows)]
    if norm.as_bytes().get(1) == Some(&b':') && !norm.as_bytes().get(2).is_some_and(|c| *c == b'/')
    {
        return Err("drive-relative path forbidden".into());
    }
    for c in p.components() {
        match c {
            Component::ParentDir => (),
            Component::Normal(n) => {
                let n = n.to_str().ok_or("invalid path")?;
                if n.ends_with([' ', '.']) || n.contains([':', '*', '?', '"', '<', '>', '|']) {
                    return Err("unsafe path component".into());
                }
                let stem = n.split('.').next().unwrap_or("").trim_end().to_uppercase();
                let numbered = stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|x| {
                        matches!(
                            x,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    });
                if numbered
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                {
                    return Err("device name forbidden".into());
                }
            }
            #[cfg(windows)]
            Component::Prefix(p) if !matches!(p.kind(), std::path::Prefix::Disk(_)) => {
                return Err("device path forbidden".into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn inspect(p: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(p) {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return Err("links and junctions forbidden".into());
                }
            }
            if m.file_type().is_symlink() {
                return Err("links and junctions forbidden".into());
            }
            Ok(Some(m))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err("access denied".into()),
        Err(e) => Err(format!("cannot inspect path: {e}")),
    }
}

fn hardlinks(p: &Path, m: &fs::Metadata) -> Result<u64, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = p;
        Ok(m.nlink())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let _ = m;
        let f = fs::File::open(p).map_err(|_| "cannot inspect file links".to_string())?;
        // SAFETY: this Win32 structure contains only integer fields.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the file handle is live and info points to a writable structure.
        if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } == 0 {
            return Err("cannot inspect file links".into());
        }
        Ok(info.nNumberOfLinks as u64)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (p, m);
        Err("cannot inspect file links".into())
    }
}

fn checked_root(p: &Path) -> Result<PathBuf, String> {
    validate(p)?;
    if !p.is_absolute() {
        return Err("root must be absolute".into());
    }
    local_drive(p)?;
    let mut chain: Vec<_> = p.ancestors().collect();
    chain.reverse();
    for part in chain {
        if !inspect(part)?.is_some_and(|m| m.is_dir()) {
            return Err("root directory does not exist".into());
        }
    }
    canonical(p)
}

impl Root {
    pub fn new(
        base: &Path,
        read_only: bool,
        aliases: BTreeMap<String, PathBuf>,
    ) -> Result<Self, String> {
        let base = checked_root(base)?;
        let mut roots = BTreeMap::new();
        for (alias, path) in aliases {
            if alias.is_empty()
                || alias.len() > 32
                || !alias.as_bytes()[0].is_ascii_lowercase()
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            {
                return Err("invalid read root alias".into());
            }
            roots.insert(alias, checked_root(&path)?);
        }
        Ok(Self {
            base,
            read_only,
            aliases: roots,
        })
    }

    pub fn resolve(&self, path: &str, kind: Kind) -> Result<PathBuf, String> {
        if matches!(kind, Kind::File | Kind::Entry) {
            validate(Path::new(path))?;
            return self.resolve_read(path, kind);
        }
        self.check_write_path(path)?;
        let real = match self.resolve_read(path, Kind::File) {
            Ok(real) => {
                let m = inspect(&real)?.ok_or("path does not exist")?;
                if m.permissions().readonly() {
                    return Err("target is read-only".into());
                }
                if hardlinks(&real, &m)? != 1 {
                    return Err("writing hard-linked files forbidden".into());
                }
                real
            }
            Err(e) if e == "path does not exist" && kind == Kind::Write => {
                let path = Path::new(path);
                let name = path.file_name().ok_or("invalid path")?;
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let parent =
                    self.resolve_read(parent.to_str().ok_or("invalid path")?, Kind::Entry)?;
                if !inspect(&parent)?.is_some_and(|m| m.is_dir()) {
                    return Err("parent is not a directory".into());
                }
                parent.join(name)
            }
            Err(e) => return Err(e),
        };
        self.check_write_location(&real)?;
        Ok(real)
    }

    fn check_write_path(&self, path: &str) -> Result<(), String> {
        validate(Path::new(path))?;
        if self.read_only {
            return Err("root is read-only".into());
        }
        if path.ends_with(['/', '\\'])
            || path
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|n| n == "." || n == "..")
        {
            return Err("target must be a file name".into());
        }
        let normalized = path.replace('\\', "/");
        let first = normalized.split('/').next().unwrap_or("");
        if first
            .strip_prefix('@')
            .is_some_and(|a| self.aliases.contains_key(a))
        {
            return Err("read root is read-only".into());
        }
        Ok(())
    }

    fn check_write_location(&self, real: &Path) -> Result<(), String> {
        if self.aliases.values().any(|r| inside(r, real)) {
            return Err("read root is read-only".into());
        }
        if real
            .components()
            .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git"))
        {
            return Err("writing Git metadata forbidden".into());
        }
        Ok(())
    }

    /// Prepare missing directories for a new file. Existing entries still go
    /// through the normal write checks and must never be overwritten here.
    pub fn prepare_new_file(&self, path: &str) -> Result<PathBuf, String> {
        self.check_write_path(path)?;
        let clean = self.clean_path(path)?;
        self.check_write_location(&clean)?;
        let mut parent = clean.parent().ok_or("invalid path")?;
        let mut missing = Vec::new();
        loop {
            if let Some(meta) = inspect(parent)? {
                if !meta.is_dir() {
                    return Err("parent is not a directory".into());
                }
                break;
            }
            missing.push(parent.file_name().ok_or("invalid path")?.to_owned());
            parent = parent.parent().ok_or("invalid path")?;
        }
        let existing = self.resolve_read(parent.to_str().ok_or("invalid path")?, Kind::Entry)?;
        let name = clean.file_name().ok_or("invalid path")?;
        let mut target = existing.clone();
        for part in missing.iter().rev() {
            target.push(part);
        }
        target.push(name);
        self.check_write_location(&target)?;
        if inspect(&target)?.is_some() {
            return Err("target already exists".into());
        }
        let mut dir = existing;
        for part in missing.iter().rev() {
            dir.push(part);
            match fs::create_dir(&dir) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(format!("cannot create parent directory: {e}")),
            }
            // Reject a substituted link before proceeding into the directory.
            if !inspect(&dir)?.is_some_and(|m| m.is_dir()) {
                return Err("parent is not a directory".into());
            }
        }
        let resolved = self.resolve(path, Kind::Write)?;
        if inspect(&resolved)?.is_some() {
            return Err("target already exists".into());
        }
        Ok(resolved)
    }

    fn resolve_read(&self, path: &str, kind: Kind) -> Result<PathBuf, String> {
        self.resolve_existing(path, kind, false)?
            .map(|(path, _)| path)
            .ok_or_else(|| "path does not exist".into())
    }

    /// Missing descendants are distinct from an invalid or inaccessible parent.
    pub fn resolve_entry_optional(
        &self,
        path: &str,
    ) -> Result<Option<(PathBuf, fs::Metadata)>, String> {
        validate(Path::new(path))?;
        self.resolve_existing(path, Kind::Entry, true)
    }

    fn clean_path(&self, path: &str) -> Result<PathBuf, String> {
        // Only a configured alias has special meaning. An explicit ./ keeps
        // an identically named local directory unambiguous.
        let normalized = path.replace('\\', "/");
        let (first, rest) = normalized.split_once('/').unwrap_or((&normalized, ""));
        let alias = first
            .strip_prefix('@')
            .and_then(|name| self.aliases.get(name));
        let input = if let Some(base) = alias {
            base.join(if rest.is_empty() { "." } else { rest })
        } else {
            let input = Path::new(path);
            if input.is_absolute() {
                input.to_path_buf()
            } else {
                self.base.join(input)
            }
        };
        // Resolve dot components before touching the filesystem. No link is
        // followed while inspecting the resulting chain.
        let mut clean = PathBuf::new();
        for c in input.components() {
            match c {
                Component::CurDir => (),
                Component::ParentDir => {
                    clean.pop();
                }
                _ => clean.push(c.as_os_str()),
            }
        }
        if let Some(base) = alias
            && !clean.starts_with(base)
        {
            return Err("path outside read root".into());
        }
        Ok(clean)
    }

    fn resolve_existing(
        &self,
        path: &str,
        kind: Kind,
        allow_missing: bool,
    ) -> Result<Option<(PathBuf, fs::Metadata)>, String> {
        let clean = self.clean_path(path)?;
        // The configured roots were checked when the root was created.
        // Start at the nearest one for paths beneath it.
        let trusted = std::iter::once(&self.base)
            .chain(self.aliases.values())
            .filter(|base| clean.starts_with(base))
            .max_by_key(|base| base.components().count());
        if trusted.is_none() {
            local_drive(&clean)?;
        }
        let mut current = trusted.cloned().unwrap_or_default();
        let remaining = if let Some(base) = trusted {
            clean.strip_prefix(base).map_err(|_| "invalid path")?
        } else {
            clean.as_path()
        };
        let mut last = if trusted.is_some() {
            Some(inspect(&current)?.ok_or("path does not exist")?)
        } else {
            None
        };
        for c in remaining.components() {
            if last.as_ref().is_some_and(|m: &fs::Metadata| !m.is_dir()) {
                return Err("parent is not a directory".into());
            }
            current.push(c.as_os_str());
            if !current.is_absolute() {
                continue;
            }
            match inspect(&current)? {
                Some(m) => last = Some(m),
                None if allow_missing && last.as_ref().is_some_and(|m| m.is_dir()) => {
                    return Ok(None);
                }
                None => return Err("path does not exist".into()),
            }
        }
        let m = last.ok_or("invalid path")?;
        if !(m.is_file() || kind == Kind::Entry && m.is_dir()) {
            return Err("unexpected file type".into());
        }
        let real = canonical_without_links(&clean)?;
        Ok(Some((real, m)))
    }

    /// Validate an entry from the no-follow walker under its resolved scope.
    #[cfg(not(windows))]
    pub fn resolve_walk_entry(
        &self,
        path: &Path,
        scope: &Path,
        kind: Kind,
    ) -> Result<(PathBuf, fs::Metadata), String> {
        Self::validate_walk_path(path, scope)?;
        if !matches!(kind, Kind::File | Kind::Entry) {
            return Err("invalid search entry kind".into());
        }
        let meta = inspect(path)?.ok_or("path does not exist")?;
        if !(meta.is_file() || kind == Kind::Entry && meta.is_dir()) {
            return Err("unexpected file type".into());
        }
        Ok((path.to_path_buf(), meta))
    }

    fn validate_walk_path(path: &Path, scope: &Path) -> Result<(), String> {
        validate(path)?;
        if !scope.is_absolute()
            || !path.is_absolute()
            || !path.starts_with(scope)
            || path.components().any(|c| c == Component::ParentDir)
        {
            return Err("path outside search scope".into());
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn resolve_enumerated_entry(
        &self,
        path: &Path,
        scope: &Path,
        meta: fs::Metadata,
    ) -> Result<(PathBuf, fs::Metadata), String> {
        use std::os::windows::fs::MetadataExt;
        Self::validate_walk_path(path, scope)?;
        if meta.file_attributes() & 0x400 != 0 || meta.file_type().is_symlink() {
            return Err("links and junctions forbidden".into());
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err("unexpected file type".into());
        }
        Ok((path.to_path_buf(), meta))
    }

    /// Open a file found by a walker that has already rejected reparse directories.
    /// The live handle is checked against the selected, canonical search scope.
    pub fn open_read(&self, path: &Path, scope: &Path) -> Result<fs::File, String> {
        validate(path)?;
        if !path.is_absolute() || !path.starts_with(scope) || !scope.is_absolute() {
            return Err("path outside search scope".into());
        }
        // Callers supply a path already resolved or enumerated by the
        // no-follow walker. Check the opened handle against that exact path.
        #[cfg(windows)]
        {
            use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, GetFinalPathNameByHandleW,
            };
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .map_err(|_| "cannot open file".to_string())?;
            let m = file
                .metadata()
                .map_err(|_| "cannot inspect file".to_string())?;
            use std::os::windows::fs::MetadataExt;
            if !m.is_file() || m.file_attributes() & 0x400 != 0 {
                return Err("links and non-files forbidden".into());
            }
            let mut buf = vec![0u16; 512];
            loop {
                // SAFETY: the handle is live and buf points to its allocated UTF-16 capacity.
                let n = unsafe {
                    GetFinalPathNameByHandleW(
                        file.as_raw_handle() as _,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        0,
                    )
                } as usize;
                if n == 0 {
                    return Err("cannot inspect file path".into());
                }
                if n < buf.len() {
                    let wide = std::ffi::OsString::from_wide(&buf[..n]);
                    let s = wide.to_str().ok_or("invalid file path")?;
                    let s = s.strip_prefix(r"\\?\").ok_or("invalid file path")?;
                    if s.starts_with("UNC\\")
                        || Path::new(s) != path
                        || !Path::new(s).starts_with(scope)
                    {
                        return Err("path outside search scope".into());
                    }
                    return Ok(file);
                }
                if n > 32_768 {
                    return Err("file path too long".into());
                }
                buf.resize(n + 1, 0);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err("secure file opening requires Windows".into())
        }
    }

    pub fn label(&self, path: &Path) -> String {
        let mut selected: Option<(&str, &Path)> = None;
        for (alias, root) in &self.aliases {
            if path.starts_with(root)
                && (!path.starts_with(&self.base)
                    || root.components().count() > self.base.components().count())
                && selected.is_none_or(|(_, p)| root.components().count() > p.components().count())
            {
                selected = Some((alias, root));
            }
        }
        let (prefix, base) = selected.map_or((String::new(), self.base.as_path()), |(a, p)| {
            (format!("@{a}"), p)
        });
        if prefix.is_empty() && !path.starts_with(base) {
            return path.to_string_lossy().into_owned();
        }
        let rel = path
            .components()
            .skip(base.components().count())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if prefix.is_empty() {
            if rel.is_empty() {
                ".".into()
            } else if !self.aliases.is_empty() && rel.starts_with('@') {
                format!("./{rel}")
            } else {
                rel
            }
        } else if rel.is_empty() {
            prefix
        } else {
            format!("{prefix}/{rel}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prepare_new_file_creates_only_the_normalized_destination() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let root = Root::new(&project, false, BTreeMap::new()).unwrap();
        let path = "unused/../nested/deep/file";
        assert!(root.resolve(path, Kind::Write).is_err());
        assert!(!project.join("nested").exists());
        let target = root.prepare_new_file(path).unwrap();
        assert!(!project.join("unused").exists());
        assert!(target.parent().unwrap().is_dir());
        fs::write(&target, b"new").unwrap();
        assert!(root.prepare_new_file(path).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        let other = root.prepare_new_file("../other/sub/file").unwrap();
        assert!(other.parent().unwrap().is_dir());
        assert!(dir.path().join("other/sub").is_dir());
    }

    #[test]
    fn prepare_new_file_checks_boundaries_before_creating_directories() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let shared = project.join("Shared");
        fs::create_dir_all(&shared).unwrap();
        let root = Root::new(
            &project,
            false,
            BTreeMap::from([("shared".into(), shared.clone())]),
        )
        .unwrap();
        let direct = shared.join("new/file");
        for path in [
            "@shared/new/file",
            "Shared/new/file",
            ".git/new/file",
            "new/../.git/file",
            "new/NUL/file",
        ] {
            assert!(root.prepare_new_file(path).is_err(), "{path}");
        }
        assert!(root.prepare_new_file(direct.to_str().unwrap()).is_err());
        #[cfg(windows)]
        assert!(
            root.prepare_new_file(direct.to_str().unwrap().to_uppercase().as_str())
                .is_err()
        );
        assert!(!shared.join("new").exists());
        assert!(!project.join(".git").exists());
        let readonly = Root::new(&project, true, BTreeMap::new()).unwrap();
        assert!(readonly.prepare_new_file("new/file").is_err());
        assert!(!project.join("new").exists());
    }

    #[test]
    fn prepare_new_file_never_follows_directory_links() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let outside = dir.path().join("outside");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&outside).unwrap();
        #[cfg(windows)]
        let link = std::os::windows::fs::symlink_dir(&outside, project.join("link"));
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(&outside, project.join("link"));
        #[cfg(any(windows, unix))]
        if let Err(e) = link {
            eprintln!("directory link unavailable: {e}");
            return;
        }
        let root = Root::new(&project, false, BTreeMap::new()).unwrap();
        assert!(root.prepare_new_file("link/new/file").is_err());
        assert!(!outside.join("new").exists());
    }

    #[test]
    fn prepare_new_files_can_share_new_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let root = &root;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let path = format!("new/deep/file{n}");
                    let target = root.prepare_new_file(&path).unwrap();
                    assert!(target.parent().unwrap().is_dir());
                });
            }
        });
    }
    #[test]
    fn boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let shared = dir.path().join("shared");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&shared).unwrap();
        fs::write(project.join("a"), b"a").unwrap();
        fs::write(shared.join("doc"), b"x").unwrap();
        let root = Root::new(&project, false, BTreeMap::from([("skills".into(), shared)])).unwrap();
        assert!(root.resolve("a", Kind::Edit).is_ok());
        let doc = root.resolve("@skills/doc", Kind::File).unwrap();
        assert_eq!(root.label(&doc), "@skills/doc");
        assert!(root.resolve(doc.to_str().unwrap(), Kind::Edit).is_err());
        assert!(root.resolve("@skills/../a", Kind::File).is_err());
        assert_eq!(
            fs::read(root.resolve("../shared/doc", Kind::File).unwrap()).unwrap(),
            b"x"
        );
        assert_eq!(
            fs::read(root.resolve(doc.to_str().unwrap(), Kind::File).unwrap()).unwrap(),
            b"x"
        );
        assert!(root.resolve("../shared/doc", Kind::Edit).is_err());
        for path in ["NUL.txt", "a:stream", ".git/config", "@unknown/x"] {
            assert!(root.resolve(path, Kind::Write).is_err(), "{path}");
        }
        assert!(root.resolve("new", Kind::Write).is_ok());
    }
    #[test]
    fn overlapping_roots_are_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("ref");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("doc"), b"x").unwrap();
        let root = Root::new(
            dir.path(),
            false,
            BTreeMap::from([("ref".into(), sub.clone())]),
        )
        .unwrap();
        assert!(root.resolve("ref/doc", Kind::Edit).is_err());
        assert!(
            root.resolve(sub.join("doc").to_str().unwrap(), Kind::Edit)
                .is_err()
        );
    }

    #[test]
    fn project_label_wins_over_ancestor_alias() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("doc"), b"x").unwrap();
        let root = Root::new(
            &project,
            false,
            BTreeMap::from([("outer".into(), dir.path().to_path_buf())]),
        )
        .unwrap();
        let path = root.resolve("doc", Kind::File).unwrap();
        assert_eq!(root.label(&path), "doc");
        assert_eq!(fs::read(&path).unwrap(), b"x");
        assert!(root.resolve("doc", Kind::Edit).is_err());
    }

    #[test]
    fn git_and_alias_names_are_unambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let shared = dir.path().join("shared");
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join("@skills")).unwrap();
        fs::create_dir(&shared).unwrap();
        fs::write(project.join(".git/config"), b"git").unwrap();
        fs::write(project.join("@skills/doc"), b"local").unwrap();
        fs::write(shared.join("doc"), b"shared").unwrap();
        let root = Root::new(&project, false, BTreeMap::from([("skills".into(), shared)])).unwrap();
        assert_eq!(
            fs::read(root.resolve("@skills/doc", Kind::File).unwrap()).unwrap(),
            b"shared"
        );
        let local = root.resolve("./@skills/doc", Kind::File).unwrap();
        assert_eq!(fs::read(&local).unwrap(), b"local");
        assert_eq!(root.label(&local), "./@skills/doc");
        assert!(root.resolve(".git/config", Kind::Edit).is_err());
        assert!(root.resolve(".git/new", Kind::Write).is_err());
    }

    #[test]
    fn path_limits_count_utf16() {
        assert!(check_path(&"a".repeat(32_767)).is_ok());
        assert!(check_path(&"a".repeat(32_768)).is_err());
        assert!(check_path(&"𠀀".repeat(16_384)).is_err());
        assert!(check_path(&["a"; 256].join("/")).is_ok());
        assert!(check_path(&["a"; 257].join("/")).is_ok());
    }

    #[test]
    fn deep_local_paths_and_external_reads() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let external = dir.path().join("external");
        fs::write(&external, b"outside").unwrap();
        let mut deep = project.clone();
        for _ in 0..260 {
            deep.push("d");
            fs::create_dir(&deep).unwrap();
        }
        fs::write(deep.join("file"), b"deep").unwrap();
        let root = Root::new(&project, false, BTreeMap::new()).unwrap();
        let relative = format!("{}file", "d/".repeat(260));
        let resolved = root.resolve(&relative, Kind::File).unwrap();
        assert_eq!(fs::read(resolved).unwrap(), b"deep");
        let resolved = root.resolve("../external", Kind::File).unwrap();
        assert_eq!(fs::read(&resolved).unwrap(), b"outside");
        assert_eq!(root.label(&resolved), resolved.to_string_lossy());
        assert!(root.resolve("../external", Kind::Edit).is_ok());
        let readonly = Root::new(&project, true, BTreeMap::new()).unwrap();
        assert!(readonly.resolve("../external", Kind::Edit).is_err());
    }

    #[test]
    fn write_requires_a_file_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        for path in ["new/", "new/.", "sub/..", "sub\\", "new\\."] {
            assert!(root.resolve(path, Kind::Write).is_err(), "{path}");
        }
        assert!(root.resolve("new", Kind::Write).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn open_read_checks_the_live_handle_scope() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let other = dir.path().join("other");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(project.join("doc"), b"inside").unwrap();
        fs::write(other.join("doc"), b"outside").unwrap();
        let root = Root::new(&project, false, BTreeMap::from([("other".into(), other)])).unwrap();
        let scope = root.resolve(".", Kind::Entry).unwrap();
        let doc = root.resolve("doc", Kind::File).unwrap();
        let mut text = String::new();
        root.open_read(&doc, &scope)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "inside");
        let external = root.resolve("@other/doc", Kind::File).unwrap();
        assert!(root.open_read(&external, &scope).is_err());
    }

    #[test]
    fn hardlinks_read_but_never_write() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        let link = dir.path().join("link");
        fs::write(&file, b"x").unwrap();
        if let Err(e) = fs::hard_link(&file, &link) {
            eprintln!("hard link unavailable: {e}");
            return;
        }
        let root = Root::new(dir.path(), false, BTreeMap::new()).unwrap();
        assert!(root.resolve("link", Kind::File).is_ok());
        assert!(root.resolve("file", Kind::Edit).is_err());
        assert!(root.resolve("link", Kind::Write).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_is_checked_after_canonicalization() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("File"), b"x").unwrap();
        let root = Root::new(&project, false, BTreeMap::new()).unwrap();
        assert!(root.resolve("file", Kind::File).is_ok());
        let sibling = dir.path().join("project");
        if fs::create_dir(&sibling).is_ok() {
            fs::write(sibling.join("File"), b"outside").unwrap();
            let resolved = root
                .resolve(sibling.join("File").to_str().unwrap(), Kind::Edit)
                .unwrap();
            assert_eq!(fs::read(resolved).unwrap(), b"outside");
        }
    }
}

//! Bounded regular-file reads for a trusted local capture. Callers provide
//! a canonical root. This is not protection against a racing same-UID writer.

use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

#[derive(PartialEq, Eq)]
pub(crate) struct CapturedFile {
    pub(crate) bytes: Vec<u8>,
    pub(crate) executable: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileLayout {
    Strict,
    Replacements,
}

#[derive(Clone, Copy)]
pub(crate) struct WorkingLimits {
    pub(crate) per_file: usize,
    pub(crate) total: usize,
}

impl WorkingLimits {
    pub(crate) const MOVE: Self = Self {
        per_file: 64 * 1024 * 1024,
        total: 256 * 1024 * 1024,
    };
    pub(crate) const REPO_IMPORT: Self = Self {
        per_file: 8 * 1024 * 1024,
        total: 32 * 1024 * 1024,
    };
}

pub(crate) fn prepare_directory(directory: &Path) -> anyhow::Result<()> {
    let parent = directory
        .parent()
        .ok_or_else(|| invalid("missing transfer spool parent"))?;
    require_private_directory(parent)?;
    let mut create = DirBuilder::new();
    #[cfg(unix)]
    create.mode(0o700);
    match create.create(directory) {
        Ok(()) => File::open(parent)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    require_private_directory(directory)
}

/// Validate existing storage without turning a connection check into setup.
pub(crate) fn check_directory_layout(directory: &Path) -> anyhow::Result<()> {
    let parent = directory
        .parent()
        .ok_or_else(|| invalid("missing transfer spool parent"))?;
    require_private_directory(parent)?;
    match require_private_directory(directory) {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(())
        }
        result => result,
    }
}

pub(crate) fn require_private_directory(path: &Path) -> anyhow::Result<()> {
    let metadata = path.symlink_metadata()?;
    anyhow::ensure!(metadata.is_dir(), "transfer spool must be a real directory");
    #[cfg(unix)]
    anyhow::ensure!(
        metadata.permissions().mode() & 0o777 == 0o700,
        "transfer spool is not private"
    );
    Ok(())
}

pub(crate) fn read(root: &Path, relative: &Path, max: usize) -> io::Result<Option<CapturedFile>> {
    read_with_layout(root, relative, max, FileLayout::Strict)
}

pub(crate) fn read_with_layout(
    root: &Path,
    relative: &Path,
    max: usize,
    layout: FileLayout,
) -> io::Result<Option<CapturedFile>> {
    capture_file(root, relative, layout)?
        .map(|file| read_open(&file, max))
        .transpose()
}

/// Check the same path and file type as a strict capture, without reading bytes.
pub(crate) fn capture_file_size(root: &Path, relative: &Path) -> io::Result<Option<u64>> {
    capture_file(root, relative, FileLayout::Strict)?
        .map(|file| file.metadata().map(|metadata| metadata.len()))
        .transpose()
}

/// Compare against previously captured bytes, without allocating a second copy.
pub(crate) fn matches_with_layout(
    root: &Path,
    relative: &Path,
    expected: Option<(&[u8], bool)>,
    layout: FileLayout,
) -> io::Result<bool> {
    let Some(mut file) = capture_file(root, relative, layout)? else {
        return Ok(expected.is_none());
    };
    let Some((bytes, executable)) = expected else {
        return Ok(false);
    };
    let before = file.metadata()?;
    if before.len() != bytes.len() as u64 || is_executable(&before) != executable {
        return Ok(false);
    }

    let mut buffer = [0; 16 * 1024];
    for chunk in bytes.chunks(buffer.len()) {
        let current = &mut buffer[..chunk.len()];
        file.read_exact(current)?;
        if current != chunk {
            return Ok(false);
        }
    }
    Ok(file.read(&mut buffer[..1])? == 0 && same_file(&before, &file.metadata()?))
}

fn capture_file(root: &Path, relative: &Path, layout: FileLayout) -> io::Result<Option<File>> {
    let mut path = root.to_owned();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(invalid("invalid capture path"));
        };
        if name.eq_ignore_ascii_case(".git") {
            return Err(invalid(
                "Git administration files cannot be captured as working files",
            ));
        }
        path.push(name);
        if components.peek().is_some() {
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_dir() => (),
                // A regular file in place of a directory means the indexed
                // descendants are absent. Never follow a symlink as a parent.
                Ok(metadata) if layout == FileLayout::Replacements && metadata.is_file() => {
                    return Ok(None);
                }
                Ok(_) => return Err(invalid("unsupported parent of a captured file")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }
    if layout == FileLayout::Replacements
        && path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
    {
        // An indexed file can be absent even if its name is a directory
        // now. Carried files inside that directory have separate records.
        return Ok(None);
    }
    match open(&path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    // The check also keeps a static link from being followed on other platforms.
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid("expected a regular capture file"));
    }
    let file = options.open(path)?;
    if !single_regular_file(&file.metadata()?) {
        return Err(invalid("expected a regular, unshared capture file"));
    }
    Ok(file)
}

fn read_open(file: &File, max: usize) -> io::Result<CapturedFile> {
    let before = file.metadata()?;
    if before.len() > max as u64 {
        return Err(invalid("capture file exceeds its byte limit"));
    }
    let bytes = read_sized(file, before.len())?;
    let after = file.metadata()?;
    if !same_file(&before, &after) {
        return Err(invalid("capture file changed while it was read"));
    }
    Ok(CapturedFile {
        bytes,
        executable: is_executable(&before),
    })
}

/// Call only after bounding the recorded length. Don't geometrically grow a
/// large buffer or follow an append beyond that size.
pub(crate) fn read_sized(mut reader: impl Read, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(io::Error::other)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(io::Error::other)?;
    bytes.resize(len, 0);
    reader.read_exact(&mut bytes)?;
    if reader.read(&mut [0])? != 0 {
        return Err(invalid("capture file grew while it was read"));
    }
    Ok(bytes)
}

fn single_regular_file(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    if metadata.nlink() != 1 {
        return false;
    }
    metadata.is_file()
}

fn same_file(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    if (
        before.dev(),
        before.ino(),
        before.mode(),
        before.ctime(),
        before.ctime_nsec(),
    ) != (
        after.dev(),
        after.ino(),
        after.mode(),
        after.ctime(),
        after.ctime_nsec(),
    ) {
        return false;
    }
    single_regular_file(after)
        && before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
}

fn is_executable(_metadata: &Metadata) -> bool {
    #[cfg(unix)]
    return _metadata.mode() & 0o111 != 0;
    #[cfg(not(unix))]
    false
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sized_reads_require_exact_eof() {
        assert_eq!(read_sized(&b"copy"[..], 4).unwrap(), b"copy");
        assert!(read_sized(&b"cut"[..], 4).is_err());
        assert!(read_sized(&b"extra"[..], 4).is_err());
    }

    #[test]
    fn streaming_comparison_checks_all_bytes_and_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let relative = Path::new("working");
        let bytes = vec![b'a'; 17 * 1024];
        let mut different = bytes.clone();
        different[16 * 1024] = b'b';
        std::fs::write(directory.path().join(relative), &bytes).unwrap();
        let matches = |expected| {
            matches_with_layout(directory.path(), relative, expected, FileLayout::Strict).unwrap()
        };
        assert!(matches(Some((&bytes, false))));
        assert!(!matches(None));
        assert!(!matches(Some((&different, false))));
        std::fs::remove_file(directory.path().join(relative)).unwrap();
        assert!(!matches(Some((&bytes, false))));
        assert!(matches(None));
    }
}

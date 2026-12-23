//! Streams a volume's files as a tar archive, and lists them.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufWriter, ErrorKind, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub fn is_empty(directory: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(directory)?.next().transpose()?.is_none())
}

/// Print the path of every file below `directory`, which may be missing or
/// lose files meanwhile.
pub fn list(directory: &Path, output: &mut impl Write) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => list(&entry.path(), output)?,
            Ok(_) => writeln!(output, "{}", entry.path().display())?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Write everything below `directory` as a tar archive. A file with several
/// names is stored once, as Enroute links its local copies to the bucket's files.
pub fn archive(directory: &Path, output: impl Write) -> io::Result<()> {
    let mut archive = tar::Builder::new(BufWriter::new(output));
    archive.follow_symlinks(false);
    append(&mut archive, directory, Path::new(""), &mut HashMap::new())?;
    // Without an error here, the end of the archive has reached `output`.
    archive.into_inner()?.flush()
}

fn append(
    archive: &mut tar::Builder<impl Write>,
    root: &Path,
    directory: &Path,
    linked: &mut HashMap<(u64, u64), PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(root.join(directory))? {
        let entry = entry?;
        let name = directory.join(entry.file_name());
        let metadata = entry.metadata()?;
        if metadata.is_file() && metadata.nlink() > 1 {
            let file = (metadata.dev(), metadata.ino());
            if let Some(first) = linked.get(&file) {
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&metadata);
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                archive.append_link(&mut header, &name, first)?;
                continue;
            }
            linked.insert(file, name.clone());
        }
        archive.append_path_with_name(entry.path(), &name)?;
        if metadata.is_dir() {
            append(archive, root, &name, linked)?;
        }
    }
    Ok(())
}

/// Unpack an archive of exactly `length` bytes. An archive that ends between
/// two files would otherwise look complete.
pub fn extract(directory: &Path, input: impl Read, length: u64) -> io::Result<()> {
    let mut input = Counted { input, bytes: 0 };
    let mut archive = tar::Archive::new(&mut input);
    archive.set_preserve_permissions(true);
    archive.set_overwrite(false);
    archive.unpack(directory)?;
    io::copy(&mut input, &mut io::sink())?;
    if input.bytes != length {
        let bytes = input.bytes;
        return Err(io::Error::other(format!(
            "received {bytes} of {length} bytes"
        )));
    }
    Ok(())
}

struct Counted<R> {
    input: R,
    bytes: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = self.input.read(buffer)?;
        self.bytes += length as u64;
        Ok(length)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};

    use super::*;

    fn unpack(target: &tempfile::TempDir, bytes: &[u8]) -> io::Result<()> {
        extract(target.path(), bytes, bytes.len() as u64)
    }

    fn tree(directory: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
        let mut listing = Vec::new();
        list(directory, &mut listing).unwrap();
        String::from_utf8(listing)
            .unwrap()
            .lines()
            .map(|path| {
                let name = Path::new(path).strip_prefix(directory).unwrap();
                let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
                (name.display().to_string(), (mode, fs::read(path).unwrap()))
            })
            .collect()
    }

    #[test]
    fn an_archive_restores_contents_modes_and_empty_directories() {
        let source = tempfile::tempdir().unwrap();
        let deep = source.path().join("objects").join("d".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir(source.path().join("empty")).unwrap();
        fs::write(deep.join("f".repeat(200)), vec![7; 3_000_000]).unwrap();
        fs::write(source.path().join("key"), "private").unwrap();
        fs::write(source.path().join("nothing"), "").unwrap();
        for (path, mode) in [("key", 0o600), ("empty", 0o700), ("nothing", 0o640)] {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(source.path().join(path), mode).unwrap();
        }
        let mut bytes = Vec::new();
        archive(source.path(), &mut bytes).unwrap();

        let target = tempfile::tempdir().unwrap();
        assert!(is_empty(target.path()).unwrap());
        unpack(&target, &bytes).unwrap();
        assert!(!is_empty(target.path()).unwrap());
        assert_eq!(tree(target.path()), tree(source.path()));
        assert_eq!(tree(target.path()).len(), 3);
        let empty = fs::metadata(target.path().join("empty")).unwrap();
        assert_eq!(empty.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_truncated_archive_is_an_error() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("file"), vec![1; 100_000]).unwrap();
        let mut bytes = Vec::new();
        archive(source.path(), &mut bytes).unwrap();
        let target = tempfile::tempdir().unwrap();
        assert!(unpack(&target, &bytes[..50_000]).is_err());
    }

    #[test]
    fn an_archive_that_ends_between_files_is_an_error() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("file"), "short").unwrap();
        let mut bytes = Vec::new();
        archive(source.path(), &mut bytes).unwrap();
        // One header and one block of contents; the end marker is missing.
        let target = tempfile::tempdir().unwrap();
        let length = bytes.len() as u64;
        assert!(extract(target.path(), &bytes[..1024], length).is_err());
        assert_eq!(fs::read(target.path().join("file")).unwrap(), b"short");
    }

    #[test]
    fn a_file_with_several_names_is_stored_and_restored_once() {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("objects")).unwrap();
        fs::create_dir_all(source.path().join("node").join("n".repeat(150))).unwrap();
        let first = source.path().join("objects/layer");
        let second = source
            .path()
            .join("node")
            .join("n".repeat(150))
            .join("layer");
        fs::write(&first, vec![5; 1_000_000]).unwrap();
        fs::hard_link(&first, &second).unwrap();
        std::os::unix::fs::symlink("objects/layer", source.path().join("symlink")).unwrap();
        let mut bytes = Vec::new();
        archive(source.path(), &mut bytes).unwrap();
        assert!(bytes.len() < 1_100_000, "{} bytes", bytes.len());

        let target = tempfile::tempdir().unwrap();
        unpack(&target, &bytes).unwrap();
        assert_eq!(tree(target.path()), tree(source.path()));
        let inode = |path: &Path| {
            let name = path.strip_prefix(source.path()).unwrap();
            fs::metadata(target.path().join(name)).unwrap().ino()
        };
        assert_eq!(inode(&first), inode(&second));
        assert!(target.path().join("symlink").is_symlink());
    }

    #[test]
    fn an_existing_file_is_not_replaced() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("file"), "from the backup").unwrap();
        let mut bytes = Vec::new();
        archive(source.path(), &mut bytes).unwrap();
        let target = tempfile::tempdir().unwrap();
        fs::write(target.path().join("file"), "existing").unwrap();
        assert!(unpack(&target, &bytes).is_err());
        assert_eq!(fs::read(target.path().join("file")).unwrap(), b"existing");
    }

    #[test]
    fn a_missing_directory_has_no_files_but_is_not_empty() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let mut listing = Vec::new();
        list(&missing, &mut listing).unwrap();
        assert!(listing.is_empty());
        assert!(is_empty(&missing).is_err());
    }
}

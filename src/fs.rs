//! Safe output file creation shared by attachment saving and message export.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Exclusively create an output file without following symlinks. On Unix,
/// files are created with mode `0o600` (owner read/write only). On Windows,
/// `OpenOptions` relies on the parent output directory's inherited DACL, so on
/// shared systems users should save into an owner-private directory. With
/// `force`, an existing regular file or symlink entry is removed first (never
/// followed); other entry types are refused. Without `force`, an existing entry
/// yields `AlreadyExists` so callers choose between skipping and failing.
pub(crate) fn create_output_file(path: &Path, force: bool) -> io::Result<File> {
    if force {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
                fs::remove_file(path)?;
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "destination is not a replaceable file",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// Write a file returned by [`create_output_file`], removing it if the write
/// fails so no partial output remains.
pub(crate) fn write_created_file(mut file: File, path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_output_file_writes_exclusively_and_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.bin");

        let file = create_output_file(&path, false).unwrap();
        write_created_file(file, &path, b"payload").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"payload");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "mode {mode:o} grants group/other access");
        }

        let err = create_output_file(&path, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        let file = create_output_file(&path, true).unwrap();
        write_created_file(file, &path, b"updated").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"updated");
    }

    #[test]
    fn create_output_file_force_rejects_directories_and_replaces_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();

        let err = create_output_file(&subdir, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(subdir.is_dir());

        #[cfg(unix)]
        {
            let target = dir.path().join("target.txt");
            fs::write(&target, b"sentinel").unwrap();
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();

            let err = create_output_file(&link, false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

            let file = create_output_file(&link, true).unwrap();
            write_created_file(file, &link, b"replaced").unwrap();
            assert!(!fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read(&link).unwrap(), b"replaced");
            assert_eq!(fs::read(&target).unwrap(), b"sentinel");
        }
    }
}

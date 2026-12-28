//! A file a press is writing, which has no name until it is finished.
//!
//! A pressed image is several gigabytes and can contain a Wi-Fi password. A press that is
//! interrupted must leave neither on the disk. An [`OutputFile`] is therefore opened with
//! no directory entry at all (`O_TMPFILE`). The kernel frees it when the press ends,
//! however it ends, and [`publish`](OutputFile::publish) is what gives it a name.
//!
//! A filesystem without such files gets a named temporary beside the destination
//! ([`temp_sibling`]). That one is removed when the
//! press fails, and only a press that is killed leaves it behind.

use crate::error::EngineError;
use crate::publish::{persist, temp_sibling};
use rustix::fs::{AtFlags, Mode, OFlags, CWD};
use rustix::io::Errno;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Who can read an output from the moment it exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Its owner only, mode `0600`: a file that contains a secret.
    Private,
    /// What the umask allows, as for any other file.
    Umask,
}

impl Access {
    /// The mode the file is created with, before the umask.
    fn mode(self) -> u32 {
        match self {
            Access::Private => 0o600,
            Access::Umask => 0o666,
        }
    }
}

/// An open output file with no name yet, and the destination it is for.
#[derive(Debug)]
pub struct OutputFile {
    /// The open file, readable and writable.
    file: File,
    /// The name it takes when it is published.
    dest: PathBuf,
    /// Its temporary name, on a filesystem that needs one. Removed on drop.
    named: Option<PathBuf>,
}

impl OutputFile {
    /// Open a new file for `dest`, in its directory, which is created if missing.
    ///
    /// `dest` itself is not touched, whether or not it exists.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the directory or the file cannot be created.
    pub fn create(dest: &Path, access: Access) -> Result<Self, EngineError> {
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|s| EngineError::io(dir, s))?;
        let opened = rustix::fs::open(
            dir,
            OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::from_raw_mode(access.mode()),
        );
        match opened {
            Ok(fd) => Ok(Self {
                file: File::from(fd),
                dest: dest.to_path_buf(),
                named: None,
            }),
            // How a filesystem or a kernel without unnamed files says so.
            Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOSYS) => {
                Self::create_named(dest, access)
            }
            Err(e) => Err(EngineError::io(dir, e.into())),
        }
    }

    /// [`create`](Self::create) under a temporary name.
    fn create_named(dest: &Path, access: Access) -> Result<Self, EngineError> {
        let tmp = temp_sibling(dest);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(access.mode())
            .open(&tmp)
            .map_err(|s| EngineError::io(&tmp, s))?;
        Ok(Self {
            file,
            dest: dest.to_path_buf(),
            named: Some(tmp),
        })
    }

    /// The open file.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }

    /// The name it takes when it is published.
    #[must_use]
    pub fn dest(&self) -> &Path {
        &self.dest
    }

    /// Flush the file's bytes to disk.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] naming the destination.
    pub fn sync(&self) -> Result<(), EngineError> {
        self.file
            .sync_all()
            .map_err(|s| EngineError::io(&self.dest, s))
    }

    /// Give the finished file its name, replacing any file there, once its bytes are on
    /// disk. A reader of the destination sees the old file or the whole new one.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when the bytes cannot be synced or the name cannot be taken.
    /// An earlier file at the destination then stays, and this one is gone.
    pub fn publish(mut self) -> Result<(), EngineError> {
        self.sync()?;
        let tmp = match self.named.take() {
            Some(tmp) => tmp,
            None => {
                // A link cannot replace a file, so the new one gets a name beside the
                // destination first and is renamed over it.
                let tmp = temp_sibling(&self.dest);
                let open = format!("/proc/self/fd/{}", self.file.as_raw_fd());
                rustix::fs::linkat(CWD, open, CWD, &tmp, AtFlags::SYMLINK_FOLLOW)
                    .map_err(|e| EngineError::io(&self.dest, e.into()))?;
                tmp
            }
        };
        persist(&tmp, &self.dest)
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        if let Some(tmp) = &self.named {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn entries(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Nothing appears in the directory while an output is written, so there is nothing
    /// for a killed press to leave there.
    #[test]
    fn an_unfinished_output_has_no_name_in_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("out");
        let output = OutputFile::create(&dir.join("card.img"), Access::Private).unwrap();
        output.file().write_all(b"half").unwrap();
        if output.named.is_none() {
            assert_eq!(entries(&dir), 0);
        }
        drop(output);
        assert_eq!(entries(&dir), 0);
    }

    /// Both forms replace an existing file whole, with the mode asked for and not the
    /// replaced file's, and leave no other name behind.
    #[test]
    fn a_published_output_replaces_the_file_with_its_own_mode() {
        for create in [OutputFile::create, OutputFile::create_named] {
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path().join("card.img");
            std::fs::write(&dest, b"earlier, and longer").unwrap();
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).unwrap();
            let output = create(&dest, Access::Private).unwrap();
            assert_eq!(
                output.file().metadata().unwrap().permissions().mode() & 0o777,
                0o600,
                "private before anything is written"
            );
            output.file().write_all(b"whole").unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"earlier, and longer");
            output.publish().unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"whole");
            assert_eq!(mode(&dest), 0o600);
            assert_eq!(entries(tmp.path()), 1);
        }
    }

    /// The named form is removed when it is dropped, and a destination that cannot be
    /// replaced leaves neither form's file behind.
    #[test]
    fn an_output_that_is_not_published_leaves_nothing() {
        for create in [OutputFile::create, OutputFile::create_named] {
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path().join("card.img");
            drop(create(&dest, Access::Umask).unwrap());
            assert_eq!(entries(tmp.path()), 0);

            // A directory that is not empty cannot be renamed over.
            std::fs::create_dir_all(dest.join("kept")).unwrap();
            assert!(create(&dest, Access::Umask).unwrap().publish().is_err());
            assert_eq!(entries(tmp.path()), 1);
        }
    }
}

//! Files replaced whole, and several of them together or not at all.
//!
//! The new contents are written out and flushed beside the file they are to
//! replace, and renamed over it: whoever reads the file sees one or the other.
//! Where more than one file says the same thing, each is written out, with a
//! copy of what it replaces, before the first takes its place -- so a full or
//! read-only disk changes nothing, and going back is a rename.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// New contents beside the file they are to replace. Dropped without
/// [`Staged::replace`], they are removed.
pub struct Staged {
    temporary: PathBuf,
    path: PathBuf,
}

/// `bytes`, readable as `mode` says whatever the daemon's umask, in
/// `.<name>.<suffix>` beside `path`.
pub fn stage(path: &Path, suffix: &str, mode: u32, bytes: &[u8]) -> io::Result<Staged> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let staged = Staged {
        temporary: dir.join(format!(".{}.{suffix}", name.to_string_lossy())),
        path: path.to_path_buf(),
    };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&staged.temporary)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(staged)
}

impl Staged {
    pub fn replace(self) -> io::Result<()> {
        fs::rename(&self.temporary, &self.path)?;
        sync_parent(&self.path);
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Nothing is there once it has taken its place.
        let _ = fs::remove_file(&self.temporary);
    }
}

/// What is in `path`; `None` only when there is no such file. One that is
/// there and cannot be read could not be put back.
pub fn read_if_there(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every file as given -- `None` is no file -- or every one as it was. The
/// error says which of the two it is.
pub fn replace_all(files: &[(&Path, Option<&[u8]>)], mode: u32) -> Result<(), String> {
    let unwritten = |path: &Path, error: io::Error| format!("{} yazılamadı, önceki kayıt korundu: {error}", path.display());
    let mut steps = Vec::new();
    for (path, new) in files {
        let old = read_if_there(path).map_err(|error| unwritten(path, error))?;
        if old.as_deref() == *new {
            continue;
        }
        let previous = old
            .map(|bytes| stage(path, "previous", mode, &bytes))
            .transpose()
            .map_err(|error| unwritten(path, error))?;
        let next = new
            .map(|bytes| stage(path, "next", mode, bytes))
            .transpose()
            .map_err(|error| unwritten(path, error))?;
        steps.push((*path, previous, next));
    }
    let mut done: Vec<(&Path, Option<Staged>)> = Vec::new();
    for (path, previous, next) in steps {
        let moved = match next {
            Some(next) => next.replace(),
            None => remove(path),
        };
        if let Err(error) = moved {
            let mut undone = Ok(());
            for (path, previous) in done.into_iter().rev() {
                let back = match previous {
                    Some(previous) => previous.replace(),
                    None => remove(path),
                };
                undone = undone.and(back);
            }
            return Err(match undone {
                Ok(()) => unwritten(path, error),
                Err(undo) => format!("{} yazılamadı ({error}) ve önceki kayıt geri konamadı: {undo}", path.display()),
            });
        }
        done.push((path, previous));
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    sync_parent(path);
    Ok(())
}

fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().and_then(|dir| fs::File::open(dir).ok()) {
        let _ = dir.sync_all();
    }
}

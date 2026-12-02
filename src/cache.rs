//! Sparse temp file holding the pieces received so far.

use crate::piece::{Bitmap, piece_count, piece_span};
use anyhow::{Context, Result, bail};
use iroh::SecretKey;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub struct Cache {
    path: PathBuf,
    size: u64,
    file: Mutex<File>,
    have: Mutex<Bitmap>,
    notify: Notify,
}

fn random_name() -> String {
    SecretKey::generate().to_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Cache in `%TEMP%\partywatch`. On Windows, leftovers of crashed runs are removed first
/// (files of a running instance are open and therefore survive).
pub fn create(size: u64) -> Result<Arc<Cache>> {
    let dir = std::env::temp_dir().join("partywatch");
    #[cfg(windows)]
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    create_in(&dir, size)
}

pub fn create_in(dir: &Path, size: u64) -> Result<Arc<Cache>> {
    let open = || -> std::io::Result<(PathBuf, File)> {
        std::fs::create_dir_all(dir)?;
        // A sparse file reserves nothing, so `set_len` alone never reports a full disk.
        #[cfg(windows)]
        if free_space(dir)? < size {
            return Err(ErrorKind::StorageFull.into());
        }
        let path = dir.join(format!("{}.part", random_name()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        #[cfg(windows)]
        if let Err(e) = set_sparse(&file) {
            // FAT32 or exFAT: a normal file works too, it only takes the space up front.
            tracing::warn!("temp file cannot be sparse, using a normal file: {e}");
        }
        if let Err(e) = file.set_len(size) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok((path, file))
    };
    let (path, file) = open().map_err(|e| {
        if e.kind() == ErrorKind::StorageFull {
            anyhow::anyhow!(
                "Nicht genug Speicherplatz für den Film: {:.1} GB nötig",
                size as f64 / 1e9
            )
        } else {
            anyhow::Error::new(e).context("Temp-Datei konnte nicht angelegt werden")
        }
    })?;
    Ok(Arc::new(Cache {
        path,
        size,
        file: Mutex::new(file),
        have: Mutex::new(Bitmap::empty(piece_count(size))),
        notify: Notify::new(),
    }))
}

#[cfg(windows)]
fn free_space(dir: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; unused outputs may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(windows)]
fn set_sparse(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    let mut returned = 0u32;
    // SAFETY: the handle is valid for the lifetime of `file`; no input/output buffers are used.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        done += file.seek_write(&buf[done..], offset + done as u64)?;
    }
    Ok(())
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

impl Cache {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn bitmap(&self) -> Bitmap {
        self.have.lock().unwrap().clone()
    }

    pub fn has(&self, i: u32) -> bool {
        let have = self.have.lock().unwrap();
        i < have.len() && have.has(i)
    }

    /// Stores a piece. Returns `false` (without writing) if it was already present.
    pub fn write_piece(&self, i: u32, bytes: &[u8]) -> Result<bool> {
        if i >= piece_count(self.size) {
            bail!("Stück {i} liegt außerhalb der Datei");
        }
        let (offset, len) = piece_span(self.size, i);
        if bytes.len() as u64 != len {
            bail!("Stück {i} hat falsche Länge");
        }
        // The file lock also serialises concurrent writers of the same piece.
        let file = self.file.lock().unwrap();
        if self.have.lock().unwrap().has(i) {
            return Ok(false);
        }
        write_at(&file, bytes, offset).context("Schreiben in die Temp-Datei fehlgeschlagen")?;
        self.have.lock().unwrap().set(i);
        drop(file);
        self.notify.notify_waiters();
        Ok(true)
    }

    pub fn read_piece(&self, i: u32) -> Result<Vec<u8>> {
        if i >= piece_count(self.size) {
            bail!("Stück {i} liegt außerhalb der Datei");
        }
        let (offset, len) = piece_span(self.size, i);
        let mut buf = vec![0; len as usize];
        let file = self.file.lock().unwrap();
        read_at(&file, &mut buf, offset).context("Lesen aus der Temp-Datei fehlgeschlagen")?;
        Ok(buf)
    }

    pub async fn wait_piece(&self, i: u32) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has(i) {
                return;
            }
            notified.await;
        }
    }

    pub async fn wait_complete(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.have.lock().unwrap().is_complete() {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::piece::PIECE_SIZE;

    fn test_dir() -> PathBuf {
        std::env::temp_dir().join(format!("pw-cache-test-{}", random_name()))
    }

    #[tokio::test]
    async fn write_read_and_wait() {
        let cache = create_in(&test_dir(), 2 * PIECE_SIZE + 5).unwrap();
        let waiter = {
            let c = cache.clone();
            tokio::spawn(async move { c.wait_piece(2).await })
        };
        assert!(cache.write_piece(2, &[1; 5]).unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cache.read_piece(2).unwrap(), vec![1; 5]);
        assert_eq!(cache.bitmap().count(), 1);
        assert!(cache.write_piece(3, &[1; 5]).is_err());
        assert!(cache.read_piece(3).is_err());
        assert!(cache.write_piece(0, &[1; 5]).is_err());
    }

    #[tokio::test]
    async fn second_write_is_ignored() {
        let cache = create_in(&test_dir(), 10).unwrap();
        assert!(cache.write_piece(0, &[1; 10]).unwrap());
        assert!(!cache.write_piece(0, &[2; 10]).unwrap());
        assert_eq!(cache.read_piece(0).unwrap(), vec![1; 10]);
        cache.wait_complete().await;
    }

    #[test]
    fn drop_deletes_file() {
        let cache = create_in(&test_dir(), 10).unwrap();
        let path = cache.path.clone();
        assert!(path.exists());
        drop(cache);
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn larger_than_free_space_is_refused() {
        // 10 TB: more than any test disk holds, less than NTFS allows for one file.
        let err = create_in(&test_dir(), 10_000_000_000_000)
            .err()
            .expect("cache was created");
        assert!(
            err.to_string().starts_with("Nicht genug Speicherplatz"),
            "{err:#}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn write_last_piece_of_large_file_is_fast() {
        let size = 8u64 << 30;
        let dir = test_dir();
        std::fs::create_dir_all(&dir).unwrap();
        if free_space(&dir).unwrap() < size {
            eprintln!("skipped: less than 8 GiB free in {}", dir.display());
            return;
        }
        let cache = create_in(&dir, size).unwrap();
        let last = piece_count(size) - 1;
        let (_, len) = piece_span(size, last);
        let start = std::time::Instant::now();
        cache.write_piece(last, &vec![7; len as usize]).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
}

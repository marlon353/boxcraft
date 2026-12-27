//! The file system calls that differ between the hosts QCOW2 storage runs on.
use super::Error;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::Path;

/// Identity, size and times of a file, to notice that it was edited or replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct FileStamp {
    pub length: u64,
    identity: [u64; 2],
    times: [i64; 4],
}

impl FileStamp {
    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

/// A private staging file at a known, deterministic path inside a leased folder.
/// Removes itself on drop unless published via [`StagedFile::replace`] or [`StagedFile::publish_new`].
/// If the process is killed before drop runs, recovery sweeps the known name under the folder lock.
pub(super) struct StagedFile {
    path: std::path::PathBuf,
    armed: bool,
}

impl StagedFile {
    /// Prepare a fresh private staging path at `dir.join(name)`, rejecting any symlink or
    /// foreign-owned file already at that name and removing any leftover private file first.
    pub(super) fn prepare(dir: &Path, name: &str) -> Result<Self, Error> {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() || !private(&meta) || !unlinked(&meta) {
                    return Err(Error::Disk(format!(
                        "Expected a private staging file owned by you at {}",
                        path.display()
                    )));
                }
                fs::remove_file(&path)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(Self { path, armed: true })
    }

    /// Create a fresh private (`0o600` on Unix) file at `dir.join(name)` without following links.
    pub(super) fn create(dir: &Path, name: &str) -> Result<(Self, File), Error> {
        let staged = Self::prepare(dir, name)?;
        let file = create_new(&staged.path)?;
        Ok((staged, file))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Replace `target` atomically with this staging file. The file under `target` may be open here.
    pub(super) fn replace(mut self, target: &Path) -> io::Result<()> {
        fs::rename(&self.path, target)?;
        self.armed = false;
        Ok(())
    }

    /// Publish this staging file at `target` without replacing an existing entry.
    pub(super) fn publish_new(mut self, target: &Path) -> io::Result<()> {
        rename_new(&self.path, target)?;
        self.armed = false;
        Ok(())
    }
}

impl std::ops::Deref for StagedFile {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for StagedFile {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<std::ffi::OsStr> for StagedFile {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Attempt a filesystem copy-on-write clone into a new name, never a full
/// copy. The caller can then use a format-aware conversion when unavailable.
pub(super) fn try_reflink_stage(dir: &Path, src: &File) -> Result<Option<tempfile::TempPath>, Error> {
    #[cfg(target_os = "macos")]
    return unix::clone_stage(dir, src);
    #[cfg(target_os = "linux")]
    {
        let stage = tempfile::Builder::new().prefix("clone-").tempfile_in(dir)?;
        if unix::try_reflink(src, stage.as_file())? {
            stage.as_file().sync_all()?;
            return Ok(Some(stage.into_temp_path()));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (dir, src);
    #[cfg(not(target_os = "macos"))]
    Ok(None)
}

/// A private, independently writable staging image at the known filename `name` inside `dir`.
/// On APFS this shares unchanged filesystem blocks, just as Linux's FICLONE path does.
pub(super) fn stage_image_as(dir: &Path, src: &File, name: &str) -> Result<StagedFile, Error> {
    #[cfg(target_os = "macos")]
    if let Some(stage) = unix::clone_stage_as(dir, src, name)? {
        return Ok(stage);
    }

    let (stage, file) = StagedFile::create(dir, name)?;
    copy_image(dir, src, &file)?;
    file.sync_all()?;
    drop(file);
    Ok(stage)
}

/// A private, independently writable staging image. On APFS this shares
/// unchanged filesystem blocks, just as Linux's FICLONE path does.
pub(super) fn stage_image(dir: &Path, src: &File) -> Result<tempfile::TempPath, Error> {
    #[cfg(target_os = "macos")]
    if let Some(stage) = unix::clone_stage(dir, src)? {
        return Ok(stage);
    }

    let stage = tempfile::Builder::new().prefix("snapshot-").tempfile_in(dir)?;
    copy_image(dir, src, stage.as_file())?;
    stage.as_file().sync_all()?;
    Ok(stage.into_temp_path())
}

#[cfg(all(unix, test))]
pub(super) use unix::sparse_copy;
#[cfg(unix)]
pub(super) use unix::{
    Folder, copy_image, create_dir, create_new, flush, free_bytes, is_fifo, is_socket, open_source, owned, plain,
    private, rename_new, restrict, stage_dir, stamp, sync_dir, unlinked,
};
#[cfg(windows)]
pub(super) use windows::{
    Folder, copy_image, create_dir, create_new, flush, free_bytes, is_fifo, is_socket, open_source, owned, plain,
    private, rename_new, restrict, stage_dir, stamp, sync_dir, unlinked,
};

#[cfg(unix)]
mod unix {
    use super::{Error, File, FileStamp, Metadata, Path, fs, io};
    use rustix::fs::{Mode, OFlags, SeekFrom, open, openat, seek, statat, statvfs};
    use rustix::io::Errno;
    use std::os::unix::fs::{DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    const GIB: u64 = 1024 * 1024 * 1024;

    pub fn stamp(file: &File) -> io::Result<FileStamp> {
        let md = file.metadata()?;
        Ok(FileStamp {
            length: md.len(),
            identity: [md.dev(), md.ino()],
            times: [md.ctime(), md.ctime_nsec(), md.mtime(), md.mtime_nsec()],
        })
    }
    pub fn owned(md: &Metadata) -> bool {
        md.uid() == rustix::process::geteuid().as_raw()
    }
    /// Owned by this user with no access for anyone else.
    pub fn private(md: &Metadata) -> bool {
        owned(md) && md.mode() & 0o077 == 0
    }
    pub fn unlinked(md: &Metadata) -> bool {
        md.nlink() == 1
    }
    pub fn is_socket(md: &Metadata) -> bool {
        md.file_type().is_socket()
    }
    pub fn is_fifo(md: &Metadata) -> bool {
        md.file_type().is_fifo()
    }
    pub fn create_dir(path: &Path) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    pub fn stage_dir(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
        tempfile::Builder::new().prefix(prefix).permissions(fs::Permissions::from_mode(0o700)).tempdir_in(parent)
    }
    pub fn create_new(path: &Path) -> io::Result<File> {
        File::options().create_new(true).write(true).mode(0o600).open(path)
    }
    /// Take a file another program wrote away from group and others, and flush it.
    pub fn restrict(path: &Path) -> io::Result<()> {
        let file = File::open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()
    }
    pub fn flush(path: &Path) -> io::Result<()> {
        File::open(path)?.sync_all()
    }
    pub fn sync_dir(path: &Path) -> io::Result<()> {
        File::open(path)?.sync_all()
    }
    /// A canonical path in the form other programs take.
    pub fn plain(path: std::path::PathBuf) -> std::path::PathBuf {
        path
    }
    pub fn free_bytes(path: &Path) -> io::Result<u64> {
        let stat = statvfs(path)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    /// Rename without replacing anything.
    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        return Ok(rustix::fs::renameat_with(
            rustix::fs::CWD,
            from,
            rustix::fs::CWD,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )?);
        // shortcut: checked, then renamed, so another writer could take the name in between. Only
        // BoxCraft writes these private folders. Use renamex_np if that ever changes.
        #[cfg(not(target_os = "linux"))]
        match fs::symlink_metadata(to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
            Err(e) => Err(e),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }
    const SOURCE: OFlags = OFlags::RDONLY.union(OFlags::CLOEXEC).union(OFlags::NOFOLLOW).union(OFlags::NONBLOCK);
    /// Open a file the user chose, never through a link and never waiting on a pipe.
    pub fn open_source(path: &Path) -> io::Result<File> {
        Ok(File::from(open(path, SOURCE, Mode::empty())?))
    }
    /// A folder held open, so the files of one machine are all looked up in the same place.
    pub struct Folder(rustix::fd::OwnedFd);
    impl Folder {
        pub fn open(path: &Path) -> io::Result<Self> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            Ok(Self(open(path, flags, Mode::empty())?))
        }
        pub fn file(&self, name: &std::ffi::OsStr) -> io::Result<File> {
            Ok(File::from(openat(&self.0, name, SOURCE, Mode::empty())?))
        }
        pub fn subdir(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            Ok(Self(openat(&self.0, name, flags, Mode::empty())?))
        }
        pub fn has(&self, name: &std::ffi::OsStr) -> bool {
            statat(&self.0, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok()
        }
    }

    /// Visit allocated data ranges without retaining an unbounded extent list.
    fn extents(src: &File, length: u64, mut visit: impl FnMut(u64, u64) -> Result<(), Error>) -> Result<u64, Error> {
        let mut offset = 0;
        let mut total = 0;
        while offset < length {
            let start = match seek(src, SeekFrom::Data(offset)) {
                Ok(data) => data,
                Err(Errno::NXIO) => break, // trailing hole
                Err(e) => return Err(Error::Disk(format!("Cannot locate sparse image data ({e})"))),
            };
            let end = seek(src, SeekFrom::Hole(start))
                .map_err(|e| Error::Disk(format!("Cannot locate sparse image holes ({e})")))?;
            if start < offset || end <= start || end > length {
                return Err(Error::Disk("Invalid or changing disk extent".into()));
            }
            visit(start, end)?;
            total += end - start;
            offset = end;
        }
        Ok(total)
    }

    pub(in super::super) fn sparse_copy(dir: &Path, src: &File, dst: &File) -> Result<(), Error> {
        let length = src.metadata()?.len();
        let size = extents(src, length, |_, _| Ok(()))?;
        super::super::free_space(dir, size.saturating_add(GIB))?;
        dst.set_len(0)?;
        dst.set_len(length)?;
        let mut buf = vec![0; 256 * 1024];
        let mut remaining = size;
        extents(src, length, |mut start, end| {
            remaining = remaining
                .checked_sub(end - start)
                .ok_or_else(|| Error::Disk("Disk changed during snapshot preparation".into()))?;
            while start < end {
                let count = (end - start).min(buf.len() as u64) as usize;
                let block = &mut buf[..count];
                src.read_exact_at(block, start)?;
                // Some filesystems report holes as data. Retain zero ranges
                // as holes even when the extent map is conservative.
                if block.iter().any(|&b| b != 0) {
                    dst.write_all_at(block, start)?;
                }
                start += count as u64;
            }
            Ok(())
        })?;
        if remaining != 0 {
            return Err(Error::Disk("Disk changed during snapshot preparation".into()));
        }
        Ok(())
    }

    /// APFS can clone an open source file to a deterministic staging name inside a leased folder.
    /// `StagedFile::prepare` removes any leftover private file at `name` (refusing symlinks or
    /// foreign entries) so `fclonefileat` creates `name` fresh without replacing a conflicting entry.
    #[cfg(target_os = "macos")]
    pub(super) fn clone_stage_as(dir: &Path, src: &File, name: &str) -> Result<Option<super::StagedFile>, Error> {
        use rustix::fs::{CloneFlags, fclonefileat};

        let stage = super::StagedFile::prepare(dir, name)?;
        let folder = open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(io::Error::from)?;
        match fclonefileat(src, &folder, name, CloneFlags::NOFOLLOW | CloneFlags::NOOWNERCOPY) {
            Ok(()) => {
                restrict(stage.path())?;
                Ok(Some(stage))
            }
            Err(Errno::NOTSUP | Errno::OPNOTSUPP | Errno::XDEV | Errno::NOSYS) => Ok(None),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    /// APFS can clone an open source file to a new name. Unlike FICLONE,
    /// fclonefileat refuses an existing destination; release only our own
    /// temporary name before calling it. Never replace a conflicting entry.
    #[cfg(target_os = "macos")]
    pub(super) fn clone_stage(dir: &Path, src: &File) -> Result<Option<tempfile::TempPath>, Error> {
        use rustix::fs::{CloneFlags, fclonefileat};

        let stage = tempfile::Builder::new().prefix("snapshot-").tempfile_in(dir)?;
        let path = stage.path().to_owned();
        let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let folder = open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(io::Error::from)?;
        stage.close()?;
        match fclonefileat(src, &folder, name, CloneFlags::NOFOLLOW | CloneFlags::NOOWNERCOPY) {
            Ok(()) => {
                let stage = tempfile::TempPath::try_from_path(path)?;
                restrict(&stage)?;
                Ok(Some(stage))
            }
            Err(Errno::NOTSUP | Errno::OPNOTSUPP | Errno::XDEV | Errno::NOSYS) => Ok(None),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn try_reflink(src: &File, dst: &File) -> Result<bool, Error> {
        match rustix::fs::ioctl_ficlone(dst, src) {
            Ok(()) => Ok(true),
            Err(Errno::NOTSUP | Errno::NOTTY | Errno::INVAL | Errno::XDEV | Errno::NOSYS) => Ok(false),
            Err(e) => Err(io::Error::from(e).into()),
        }
    }

    /// A private working copy of an image in `dir`: a reflink where the file system has one, else its data ranges.
    pub fn copy_image(dir: &Path, src: &File, dst: &File) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        if try_reflink(src, dst)? {
            return Ok(());
        }
        sparse_copy(dir, src, dst)
    }
}

#[cfg(windows)]
mod windows {
    use super::{Error, File, FileStamp, Metadata, Path, fs, io};
    use std::os::windows::fs::MetadataExt;
    use std::path::PathBuf;

    const GIB: u64 = 1024 * 1024 * 1024;

    pub fn stamp(file: &File) -> io::Result<FileStamp> {
        let md = file.metadata()?;
        let info = winapi_util::file::information(file)?;
        Ok(FileStamp {
            length: md.len(),
            identity: [info.volume_serial_number(), info.file_index()],
            times: [md.creation_time() as i64, md.last_write_time() as i64, 0, 0],
        })
    }
    // shortcut: no owner or ACL check, as for Hyper-V disks. The machine folders inherit the permissions
    // of the library's folder, so keep the library in a private folder. Add an ACL check for shared computers.
    pub fn owned(_: &Metadata) -> bool {
        true
    }
    pub fn private(_: &Metadata) -> bool {
        true
    }
    pub fn unlinked(_: &Metadata) -> bool {
        true
    }
    /// A Windows socket is a file with a reparse point that is not a link.
    pub fn is_socket(md: &Metadata) -> bool {
        md.is_file() && md.file_attributes() & 0x400 != 0
    }
    pub fn is_fifo(_: &Metadata) -> bool {
        false
    }
    pub fn create_dir(path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }
    pub fn stage_dir(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
        tempfile::Builder::new().prefix(prefix).tempdir_in(parent)
    }
    pub fn create_new(path: &Path) -> io::Result<File> {
        File::options().create_new(true).write(true).open(path)
    }
    pub fn restrict(path: &Path) -> io::Result<()> {
        flush(path)
    }
    /// Windows flushes only through a handle that may write.
    pub fn flush(path: &Path) -> io::Result<()> {
        File::options().write(true).open(path)?.sync_all()
    }
    /// Windows has no handle to flush a folder through. NTFS journals the rename itself.
    pub fn sync_dir(_: &Path) -> io::Result<()> {
        Ok(())
    }
    /// A canonical path without the `\\?\` prefix, which qemu-img and .NET do not take.
    pub fn plain(path: PathBuf) -> PathBuf {
        match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
            _ => path,
        }
    }
    /// Free bytes on the volume of `path`, asked of PowerShell because this crate forbids unsafe code.
    pub fn free_bytes(path: &Path) -> io::Result<u64> {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is unavailable"))?;
        let output = std::process::Command::new(PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            // The path travels as data, never as PowerShell code.
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
            .arg("$ErrorActionPreference = 'Stop'; [System.IO.DriveInfo]::new([System.IO.Path]::GetPathRoot($env:BOXCRAFT_FOLDER)).AvailableFreeSpace")
            .env("BOXCRAFT_FOLDER", plain(std::path::absolute(path)?))
            .stdin(std::process::Stdio::null())
            .output()?;
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .map_err(|_| io::Error::other("Cannot read the free space of the library's drive"))
    }
    // shortcut: checked, then renamed, so another writer could take the name in between. Only
    // BoxCraft writes these folders.
    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        match fs::symlink_metadata(to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
            Err(e) => Err(e),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }
    /// Open a file the user chose, never through a link.
    pub fn open_source(path: &Path) -> io::Result<File> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::other("Expected a regular file, not a link"));
        }
        File::open(path)
    }
    pub struct Folder(PathBuf);
    impl Folder {
        pub fn open(path: &Path) -> io::Result<Self> {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::other("Expected a real folder, not a link"));
            }
            Ok(Self(path.to_path_buf()))
        }
        pub fn file(&self, name: &std::ffi::OsStr) -> io::Result<File> {
            open_source(&self.0.join(name))
        }
        pub fn subdir(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
            Self::open(&self.0.join(name))
        }
        pub fn has(&self, name: &std::ffi::OsStr) -> bool {
            fs::symlink_metadata(self.0.join(name)).is_ok()
        }
    }
    /// A private working copy of an image in `dir`.
    pub fn copy_image(dir: &Path, mut src: &File, mut dst: &File) -> Result<(), Error> {
        super::super::free_space(dir, src.metadata()?.len().saturating_add(GIB))?;
        dst.set_len(0)?;
        io::copy(&mut src, &mut dst)?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod stage_tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn staged_image_preserves_sparse_bytes_and_is_independently_writable() {
        let dir = tempfile::tempdir().unwrap();
        let source = create_new(&dir.path().join("original")).unwrap();
        source.set_len(8 * 1024 * 1024).unwrap();
        source.write_all_at(b"first", 0).unwrap();
        source.write_all_at(b"last", 7 * 1024 * 1024).unwrap();
        source.sync_all().unwrap();
        // The source is opened read-only just as a disk lease opens it.
        let source = File::open(dir.path().join("original")).unwrap();
        #[cfg(target_os = "macos")]
        let stage = match unix::clone_stage(dir.path(), &source).unwrap() {
            Some(stage) => {
                eprintln!("native filesystem clone succeeded");
                stage
            }
            None => stage_image(dir.path(), &source).unwrap(),
        };
        #[cfg(not(target_os = "macos"))]
        let stage = stage_image(dir.path(), &source).unwrap();
        let staged = File::options().read(true).write(true).open(&stage).unwrap();
        assert_eq!(staged.metadata().unwrap().len(), source.metadata().unwrap().len());
        assert!(!stamp(&source).unwrap().same_file(&stamp(&staged).unwrap()));
        assert!(private(&staged.metadata().unwrap()));
        let mut block = [0; 5];
        staged.read_exact_at(&mut block, 0).unwrap();
        assert_eq!(&block, b"first");
        staged.read_exact_at(&mut block[..4], 7 * 1024 * 1024).unwrap();
        assert_eq!(&block[..4], b"last");
        staged.read_exact_at(&mut block, 1024 * 1024).unwrap();
        assert_eq!(block, [0; 5]);
        staged.write_all_at(b"other", 0).unwrap();
        source.read_exact_at(&mut block, 0).unwrap();
        assert_eq!(&block, b"first");
        let path = stage.to_path_buf();
        drop(staged);
        drop(stage);
        assert!(!path.exists());

        // Fixed-name staging removes an abandoned private file at the same name and cleans up on drop.
        let fixed_name = "tx-stage-system.qcow2";
        let fixed_path = dir.path().join(fixed_name);
        create_new(&fixed_path).unwrap().write_all_at(b"stale", 0).unwrap();
        let stage = stage_image_as(dir.path(), &source, fixed_name).unwrap();
        assert_eq!(stage.path(), fixed_path);
        let reopened = File::open(stage.path()).unwrap();
        assert_eq!(reopened.metadata().unwrap().len(), source.metadata().unwrap().len());
        drop(reopened);
        drop(stage);
        assert!(!fixed_path.exists());

        // A symlink at the fixed staging name is refused without touching its target.
        let outside = dir.path().join("outside");
        create_new(&outside).unwrap().write_all_at(b"keep", 0).unwrap();
        std::os::unix::fs::symlink(&outside, &fixed_path).unwrap();
        assert!(stage_image_as(dir.path(), &source, fixed_name).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        fs::remove_file(&fixed_path).unwrap();
    }
}

#[cfg(test)]
#[test]
fn file_stamp_distinguishes_distinct_files_and_matches_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.bin");
    let second = dir.path().join("second.bin");
    fs::write(&first, b"one").unwrap();
    fs::write(&second, b"two").unwrap();
    let f1 = File::open(&first).unwrap();
    let f1_again = File::open(&first).unwrap();
    let f2 = File::open(&second).unwrap();
    assert!(stamp(&f1).unwrap().same_file(&stamp(&f1_again).unwrap()));
    assert!(!stamp(&f1).unwrap().same_file(&stamp(&f2).unwrap()));
}

//! OS primitives shared by the chainz crates.
//!
//! A leaf crate: it depends on no other chainz crate, prints nothing and
//! has no async runtime. Everything private is owner-only: directories are
//! mode 0700, files 0600.
//!
//! - [`create_private_dir`], [`write_private`] (atomic and durable),
//!   [`read_private`] (tightens loose permissions), [`tighten_private`],
//!   [`open_private_log`];
//! - unix sockets: [`SocketPath`] (paths too long for `sockaddr_un`),
//!   [`bind_private_socket`] and the [`SocketFile`] it leaves;
//! - file locks whose holder is alive while it holds them: [`probe_lock`]
//!   asks, [`try_lock_file`] and [`lock_file`] take one;
//! - [`FileStamp`], enough metadata to see that a file changed;
//! - [`now_ms`] and [`now_secs`], the wall clock as unix time.
//!
//! chainz supports Linux and macOS only.
//!
//! Internal to [chainz](https://crates.io/crates/chainz), published only so
//! the binary can be installed: there is no stable API, and any release may
//! break it.

#[cfg(not(unix))]
compile_error!("chainz supports Linux and macOS only");

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PRIVATE_DIR_MODE: u32 = 0o700;
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// Whether permission bits `mode` give nothing to group or other.
pub fn is_private_mode(mode: u32) -> bool {
    mode & 0o077 == 0
}

/// Create `dir` (and any missing parents) and restrict it to the owner.
///
/// A new `dir` is created mode 0700. An existing one with group or other
/// bits set is tightened to 0700. Parents are created with the default
/// mode.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(PRIVATE_DIR_MODE).create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", dir.display()),
        ));
    }
    if !is_private_mode(meta.permissions().mode()) {
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
    }
    Ok(())
}

/// Atomically and durably replace `path` with `contents`, mode 0600:
/// temp file in the same directory, fsync, rename, fsync the directory.
///
/// A symlinked `path` (a dotfiles checkout, say) stays a symlink: the file
/// it points to is replaced instead. Only a directory chainz owns, the one
/// holding a regular `path`, is created and restricted to the owner.
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let target = resolve_symlinks(path)?;
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    if target == path {
        create_private_dir(dir)?;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut temp = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .tempfile_in(dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|e| e.error)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Follow `path` through any symlinks to the file they finally name (which
/// need not exist yet). A path that is not a symlink is returned as is.
fn resolve_symlinks(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    // The kernel's own limit on nested links (Linux MAXSYMLINKS).
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&current)?;
                current = match current.parent() {
                    Some(parent) if target.is_relative() => parent.join(target),
                    _ => target,
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links at {}",
        path.display()
    )))
}

/// The text of a file read by [`read_private`].
#[derive(Debug)]
pub struct PrivateText {
    pub text: String,
    /// Set when the file was too open and could not be tightened to 0600.
    pub warning: Option<PermissionWarning>,
}

/// A file that [`read_private`] could not restrict to mode 0600. Not an
/// error: the file was still read.
#[derive(Debug)]
pub struct PermissionWarning {
    pub path: PathBuf,
    /// Why `chmod` failed.
    pub error: io::Error,
}

impl fmt::Display for PermissionWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "could not restrict {} to mode 0600: {}",
            self.path.display(),
            self.error
        )
    }
}

/// Read a file and tighten its permissions to 0600 if group/other bits are
/// set. `Ok(None)` when the file does not exist.
///
/// Only a file the current user owns is tightened, and a failed `chmod` is
/// a [`PermissionWarning`], not an error: a read-only config (a
/// home-manager symlink into `/nix/store`, say) must stay readable.
pub fn read_private(path: &Path) -> io::Result<Option<PrivateText>> {
    read_private_as(path, current_uid())
}

fn read_private_as(path: &Path, uid: u32) -> io::Result<Option<PrivateText>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (_, warning) = tighten(&file, path, uid)?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(PrivateText { text, warning }))
}

/// The file at `path` after tightening it as [`read_private`] does.
#[derive(Debug)]
pub struct Tightened {
    /// Its permission bits afterwards: still loose for a file another user
    /// owns, or one `chmod` failed on.
    pub mode: u32,
    /// Why `chmod` failed, when it did.
    pub warning: Option<PermissionWarning>,
}

/// Tighten the file at `path` to mode 0600, as [`read_private`] does,
/// without reading it. `Ok(None)` when it does not exist.
pub fn tighten_private(path: &Path) -> io::Result<Option<Tightened>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (mode, warning) = tighten(&file, path, current_uid())?;
    Ok(Some(Tightened { mode, warning }))
}

/// The one rule: a loose file `uid` owns is set to 0600; a failed `chmod`
/// is a warning. Returns the mode afterwards.
fn tighten(file: &File, path: &Path, uid: u32) -> io::Result<(u32, Option<PermissionWarning>)> {
    let meta = file.metadata()?;
    let mode = meta.permissions().mode() & 0o7777;
    if is_private_mode(mode) || meta.uid() != uid {
        return Ok((mode, None));
    }
    match file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE)) {
        Ok(()) => Ok((PRIVATE_FILE_MODE, None)),
        Err(error) => Ok((
            mode,
            Some(PermissionWarning {
                path: path.to_path_buf(),
                error,
            }),
        )),
    }
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Open `path` for reading and writing, creating it mode 0600 if missing
/// and never truncating it: a lock file, say.
fn open_private(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .open(path)
}

/// How [`open_private_log`] treats what a log already holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    /// Keep it and write after it.
    Append,
    /// Empty it first.
    Truncate,
}

/// Open a log for appending, creating it mode 0600 if missing. Its
/// directory is the caller's: a `serve --log` path's is the user's own, not
/// to be created or tightened.
pub fn open_private_log(path: &Path, mode: LogMode) -> io::Result<File> {
    let file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(PRIVATE_FILE_MODE)
        .open(path)?;
    if mode == LogMode::Truncate {
        file.set_len(0)?;
    }
    Ok(file)
}

/// [`open_private_log`] for a log in a directory of chainz's own (the state
/// directory), creating that directory owner-only when missing.
pub fn open_own_log(path: &Path, mode: LogMode) -> io::Result<File> {
    create_parent(path)?;
    open_private_log(path, mode)
}

/// A unix socket path short enough for `sockaddr_un` (about 107 bytes).
///
/// A path that fits is used as it is. A longer one (a deep
/// `XDG_RUNTIME_DIR`, a sandboxed test directory) is reached on Linux
/// through `/proc/self/fd/<dir>/<name>`, with the directory held open for
/// as long as this value lives. Elsewhere the long path is passed through
/// and the bind or connect reports the error.
#[derive(Debug)]
pub struct SocketPath {
    path: PathBuf,
    _dir: Option<File>,
}

impl SocketPath {
    /// Longest path used directly.
    const MAX_DIRECT: usize = 100;

    /// Resolve `path` for binding or connecting.
    pub fn new(path: &Path) -> io::Result<Self> {
        let direct = SocketPath {
            path: path.to_path_buf(),
            _dir: None,
        };
        if path.as_os_str().len() <= Self::MAX_DIRECT || !cfg!(target_os = "linux") {
            return Ok(direct);
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(direct);
        };
        use std::os::fd::AsRawFd;
        let dir = File::open(parent)?;
        Ok(SocketPath {
            path: PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name),
            _dir: Some(dir),
        })
    }

    /// The path to hand to `bind` or `connect`.
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

/// Bind a unix socket at `path`, mode 0600. A file already there is stale
/// (the caller holds the lock that owns the path) and is replaced. The
/// [`SocketFile`] removes the socket file when dropped.
pub fn bind_private_socket(path: &Path) -> io::Result<(UnixListener, SocketFile)> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(SocketPath::new(path)?.as_path())?;
    let file = SocketFile {
        path: path.to_path_buf(),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok((listener, file))
}

/// A socket file [`bind_private_socket`] made, removed when this is
/// dropped.
#[derive(Debug)]
pub struct SocketFile {
    path: PathBuf,
}

impl SocketFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// One non-blocking attempt at an exclusive `flock` on `file`: `Ok(true)`
/// when it is now held (until `file` is closed or unlocked), `Ok(false)`
/// when another open file description holds it.
fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether someone holds the lock on the file at `path` (a process that
/// is alive for as long as it holds it). One *shared*, non-blocking
/// `flock` attempt, released at once: two probes never contend, and a
/// probe delays a [`lock_file`] or [`try_lock_file`] only for the moment
/// it holds it. A missing file is not held; nothing is created.
pub fn probe_lock(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// How hard [`try_lock_file`] tries a lock someone else holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contention {
    /// Give up at once.
    GiveUp,
    /// Retry for up to [`PROBE_GRACE`]: a lock held only by a
    /// [`probe_lock`] is taken; one held by a live process is not.
    OutwaitProbes,
}

/// How long [`Contention::OutwaitProbes`] retries. A probe holds its lock
/// for microseconds; this leaves room for a loaded machine.
pub const PROBE_GRACE: Duration = Duration::from_millis(100);
const PROBE_RETRY: Duration = Duration::from_millis(2);

/// Take the exclusive lock on the file at `path` without blocking:
/// `Ok(None)` when another process holds it (see [`Contention`]). The
/// file is created mode 0600 if missing, and its directory owner-only.
/// The lock is held until the returned file is closed.
///
/// A holder may remove the file when it is done; a lock taken on a file
/// that was removed in between is retried on the new one, since a lock on
/// a file nobody else will open rules nothing out.
pub fn try_lock_file(path: &Path, contention: Contention) -> io::Result<Option<File>> {
    create_parent(path)?;
    let deadline = Instant::now() + PROBE_GRACE;
    loop {
        let file = open_private(path)?;
        if try_lock(&file)? {
            if same_file(&file, path)? {
                return Ok(Some(file));
            }
            continue;
        }
        if contention == Contention::GiveUp || Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(PROBE_RETRY);
    }
}

/// Block until the exclusive lock on the file at `path` is held, creating
/// the file (mode 0600) and its directory (owner-only) if missing. The
/// lock is held until the returned file is closed.
pub fn lock_file(path: &Path) -> io::Result<File> {
    create_parent(path)?;
    let file = open_private(path)?;
    file.lock()?;
    Ok(file)
}

fn create_parent(path: &Path) -> io::Result<()> {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => create_private_dir(dir),
        None => Ok(()),
    }
}

/// Whether `file` is still the file at `path`.
fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::metadata(path) {
        Ok(now) => Ok((held.dev(), held.ino()) == (now.dev(), now.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Enough of a file's metadata to see that it changed. Config writes are
/// atomic renames, so the inode changes even when the size and the
/// (coarse-grained) modification time come out the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    dev: u64,
    ino: u64,
    ctime: (i64, i64),
}

impl FileStamp {
    /// The stamp of the file at `path` (following symlinks); `None` when it
    /// can't be read (a missing file, say).
    pub fn of(path: &Path) -> Option<FileStamp> {
        let meta = fs::metadata(path).ok()?;
        Some(FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// Unix time in milliseconds (0 before the epoch).
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A duration in whole milliseconds, saturating at `u32::MAX` (about 50
/// days): every latency chainz records or shows.
pub fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

/// The exit code a shell reports for a process ended by signal `signal`:
/// 128 plus its number (130 for Ctrl-C).
pub fn signal_exit_code(signal: i32) -> i32 {
    128 + signal
}

/// Unix time in whole seconds (0 before the epoch).
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn private_dirs_are_created_and_tightened() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("a/b/chainz");
        create_private_dir(&new).unwrap();
        assert_eq!(mode(&new), 0o700);
        fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&new).unwrap();
        assert_eq!(mode(&new), 0o700);

        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(create_private_dir(&file).is_err());
    }

    #[test]
    fn writes_are_private_and_create_the_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chainz/config.toml");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(mode(&path), 0o600);
        // No temp files are left behind.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn writes_through_a_symlink_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("dotfiles");
        fs::create_dir(&real_dir).unwrap();
        let real = real_dir.join("config.toml");
        fs::write(&real, "old").unwrap();
        let config_dir = dir.path().join("chainz");
        fs::create_dir(&config_dir).unwrap();
        let link = config_dir.join("config.toml");
        std::os::unix::fs::symlink("../dotfiles/config.toml", &link).unwrap();

        write_private(&link, b"new").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(fs::read_to_string(&link).unwrap(), "new");

        // A plain path is still replaced in place.
        let plain = config_dir.join("secrets.toml");
        write_private(&plain, b"s").unwrap();
        assert_eq!(fs::read_to_string(&plain).unwrap(), "s");
    }

    #[test]
    fn read_private_leaves_files_of_other_users_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "x").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let text = |read: Option<PrivateText>| {
            let read = read.unwrap();
            assert!(read.warning.is_none());
            read.text
        };

        // Someone else's file (a home-manager link into /nix/store, say)
        // is read without a chmod.
        let other = current_uid().wrapping_add(1);
        assert_eq!(text(read_private_as(&path, other).unwrap()), "x");
        assert_eq!(mode(&path), 0o644);

        // Our own file is tightened.
        assert_eq!(text(read_private(&path).unwrap()), "x");
        assert_eq!(mode(&path), 0o600);

        assert!(read_private(&dir.path().join("missing")).unwrap().is_none());
    }

    #[test]
    fn logs_are_private_and_appended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        open_private_log(&path, LogMode::Append)
            .unwrap()
            .write_all(b"a")
            .unwrap();
        open_private_log(&path, LogMode::Append)
            .unwrap()
            .write_all(b"b")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "ab");
        open_private_log(&path, LogMode::Truncate)
            .unwrap()
            .write_all(b"c")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "c");
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_private_socket_replaces_a_stale_one_and_goes_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.sock");
        fs::write(&path, "stale").unwrap();
        let (_listener, file) = bind_private_socket(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::os::unix::net::UnixStream::connect(&path).unwrap();
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn tighten_private_restricts_a_loose_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.toml");
        assert!(tighten_private(&path).unwrap().is_none());
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let tightened = tighten_private(&path).unwrap().unwrap();
        assert_eq!((tightened.mode, tightened.warning.is_none()), (0o600, true));
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn try_lock_reports_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = open_private(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert!(try_lock(&first).unwrap());
        // flock locks belong to the open file description: a second open
        // of the same file contends, even in the same process.
        let second = open_private(&path).unwrap();
        assert!(!try_lock(&second).unwrap());
        drop(first);
        assert!(try_lock(&second).unwrap());
    }

    #[test]
    fn probes_see_a_held_lock_and_never_contend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks/x.lock");
        assert!(!probe_lock(&path).unwrap());
        assert!(!path.exists(), "a probe creates nothing");
        let held = try_lock_file(&path, Contention::GiveUp).unwrap().unwrap();
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert!(probe_lock(&path).unwrap());
        assert!(probe_lock(&path).unwrap());
        assert!(
            try_lock_file(&path, Contention::OutwaitProbes)
                .unwrap()
                .is_none()
        );
        drop(held);
        assert!(!probe_lock(&path).unwrap());
    }

    #[test]
    fn a_patient_lock_outwaits_a_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        drop(lock_file(&path).unwrap());
        // A probe that holds its shared lock right as the lock is taken.
        let probe = File::open(&path).unwrap();
        probe.try_lock_shared().unwrap();
        assert!(try_lock_file(&path, Contention::GiveUp).unwrap().is_none());
        // Wait for the thread to be running before the grace period
        // starts: a loaded machine can take longer than it to start one.
        let (running, is_running) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            running.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(10));
            drop(probe);
        });
        is_running.recv().unwrap();
        assert!(
            try_lock_file(&path, Contention::OutwaitProbes)
                .unwrap()
                .is_some()
        );
        release.join().unwrap();
    }

    #[test]
    fn a_lock_follows_a_removed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let held = lock_file(&path).unwrap();
        // The holder removes the file as it lets go.
        fs::remove_file(&path).unwrap();
        drop(held);
        let file = try_lock_file(&path, Contention::GiveUp).unwrap().unwrap();
        assert!(same_file(&file, &path).unwrap());
        assert!(probe_lock(&path).unwrap());
    }

    #[test]
    fn a_same_size_atomic_rewrite_changes_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "a = 1\n").unwrap();
        let before = FileStamp::of(&path).unwrap();
        // Same length, same modification time: only the inode (and ctime)
        // tell the files apart.
        let tmp = dir.path().join("config.toml.tmp");
        fs::write(&tmp, "a = 2\n").unwrap();
        let file = File::options().write(true).open(&tmp).unwrap();
        file.set_modified(before.modified.unwrap()).unwrap();
        drop(file);
        fs::rename(&tmp, &path).unwrap();
        let after = FileStamp::of(&path).unwrap();
        assert_eq!((after.len, after.modified), (before.len, before.modified));
        assert_ne!(after, before);
        assert!(FileStamp::of(&dir.path().join("missing")).is_none());
    }
}

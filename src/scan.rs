//! Read a directory with each entry's type, owner, size and times.
//!
//! On macOS this is getattrlistbulk(2): one syscall returns the attributes of
//! hundreds of entries, where readdir + lstat costs one syscall per entry —
//! and per-entry lstat is what a dry run over a cache-heavy home spends its
//! time on, in the kernel. Elsewhere, and on any volume that refuses bulk
//! reads, it falls back to readdir + lstat.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Ent {
    pub name: OsString,
    pub kind: Kind,
    pub uid: u32,
    /// Apparent size (st_size). Zero for directories.
    pub len: u64,
    /// Allocated bytes (st_blocks * 512). Zero for directories.
    pub alloc: u64,
    pub mtime: f64,
    pub atime: f64,
}

impl Ent {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
}

/// Entries of dir, never following symlinks. `meta` asks for owner, sizes and
/// times; without it the fallback skips the per-entry lstat (bulk reads get
/// them for free either way).
pub fn read_dir(dir: &Path, meta: bool) -> std::io::Result<Vec<Ent>> {
    #[cfg(target_os = "macos")]
    if bulk_enabled() {
        // Any refusal falls back: a volume without bulk support, a walk root
        // that is itself a symlink (O_NOFOLLOW), one entry whose attributes
        // can't be read. Reading less than readdir would could make a busy
        // directory look untouched.
        if let Ok(v) = bulk::read_dir(dir) {
            return Ok(v);
        }
    }
    portable_read_dir(dir, meta)
}

#[cfg(target_os = "macos")]
fn bulk_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    // TIDY_NO_BULK=1 forces the portable path, for comparing the two.
    *ON.get_or_init(|| std::env::var_os("TIDY_NO_BULK").is_none())
}

pub fn portable_read_dir(dir: &Path, meta: bool) -> std::io::Result<Vec<Ent>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)?.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let kind = if ft.is_dir() {
            Kind::Dir
        } else if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let mut ent = Ent { name: e.file_name(), kind, uid: 0, len: 0, alloc: 0, mtime: 0.0, atime: 0.0 };
        if meta {
            // DirEntry::metadata is an lstat.
            let Ok(m) = e.metadata() else { continue };
            ent.uid = m.uid();
            if kind != Kind::Dir {
                ent.len = m.len();
                ent.alloc = m.blocks() * 512;
            }
            ent.mtime = crate::util::mtime(&m);
            ent.atime = crate::util::atime(&m);
        }
        out.push(ent);
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
mod bulk {
    use super::{Ent, Kind};
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::OsStringExt;
    use std::path::Path;

    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;
    const BUF: usize = 256 * 1024;

    struct Fd(i32);
    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe { libc::close(self.0) };
        }
    }

    fn rd<T: Copy>(buf: &[u8], at: usize) -> T {
        assert!(at + std::mem::size_of::<T>() <= buf.len());
        unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at).cast::<T>()) }
    }

    fn ts(buf: &[u8], at: usize) -> f64 {
        let sec: i64 = rd(buf, at);
        let nsec: i64 = rd(buf, at + 8);
        sec as f64 + nsec as f64 / 1e9
    }

    pub fn read_dir(dir: &Path) -> std::io::Result<Vec<Ent>> {
        let c = CString::new(dir.as_os_str().as_encoded_bytes())?;
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = Fd(fd);
        let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
        al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        // Packed in bit order: NAME, OBJTYPE, MODTIME, ACCTIME, OWNERID; then
        // the file group: ALLOCSIZE, DATALENGTH.
        al.commonattr = libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_ACCTIME
            | libc::ATTR_CMN_OWNERID;
        al.fileattr = libc::ATTR_FILE_ALLOCSIZE | libc::ATTR_FILE_DATALENGTH;
        let mut buf = vec![0u8; BUF];
        let mut out = Vec::new();
        loop {
            let n = unsafe {
                libc::getattrlistbulk(
                    fd.0,
                    (&mut al as *mut libc::attrlist).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::FSOPT_PACK_INVAL_ATTRS as u64,
                )
            };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if n == 0 {
                break;
            }
            let mut at = 0usize;
            for _ in 0..n {
                let len: u32 = rd(&buf, at);
                let entry = &buf[at..at + len as usize];
                at += len as usize;
                // u32 length, then attribute_set_t (5 × u32) of what came back.
                let returned_file: u32 = rd(entry, 4 + 12);
                let mut p = 4 + 20;
                let name_off: i32 = rd(entry, p);
                let name_len: u32 = rd(entry, p + 4);
                let start = (p as i64 + name_off as i64) as usize;
                let raw = &entry[start..start + name_len.saturating_sub(1) as usize];
                p += 8;
                let objtype: u32 = rd(entry, p);
                p += 4;
                let mtime = ts(entry, p);
                p += 16;
                let atime = ts(entry, p);
                p += 16;
                let uid: u32 = rd(entry, p);
                p += 4;
                let kind = match objtype {
                    VDIR => Kind::Dir,
                    VREG => Kind::File,
                    VLNK => Kind::Symlink,
                    _ => Kind::Other,
                };
                let (mut alloc, mut dlen) = (0u64, 0u64);
                if kind != Kind::Dir && returned_file != 0 {
                    alloc = rd::<i64>(entry, p).max(0) as u64;
                    dlen = rd::<i64>(entry, p + 8).max(0) as u64;
                }
                out.push(Ent { name: OsString::from_vec(raw.to_vec()), kind, uid, len: dlen, alloc, mtime, atime });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bulk reader must agree with readdir + lstat on every field.
    #[test]
    fn bulk_matches_lstat() {
        let root = std::env::temp_dir().join(format!("tidymac-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("small"), b"hello").unwrap();
        fs::write(root.join("big"), vec![7u8; 300_000]).unwrap();
        fs::write(root.join("ünï cödé"), b"x").unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", root.join("dangling")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("dirlink")).unwrap();
        let mut a = read_dir(&root, true).unwrap();
        let mut b = portable_read_dir(&root, true).unwrap();
        a.sort_by(|x, y| x.name.cmp(&y.name));
        b.sort_by(|x, y| x.name.cmp(&y.name));
        assert_eq!(a.len(), 6);
        let link = a.iter().find(|e| e.name == "dirlink").unwrap();
        assert_eq!(link.kind, Kind::Symlink, "a link to a directory must never read as one");
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.name, y.name);
            assert_eq!(x.kind, y.kind, "{:?}", x.name);
            assert_eq!(x.uid, y.uid);
            assert_eq!(x.len, y.len, "{:?}", x.name);
            assert_eq!(x.alloc, y.alloc, "{:?}", x.name);
            assert!((x.mtime - y.mtime).abs() < 1e-6);
        }
        fs::remove_dir_all(&root).unwrap();
    }
}

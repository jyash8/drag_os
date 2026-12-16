use alloc::vec::Vec;

use crate::fs::{INITRD, vfs::VNode};

/// Entry kind decoded from a cpio mode field or a tar typeflag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TarKind {
    Reg,
    Dir,
    Symlink,
    Fifo,
    Chr,
    Blk,
    Sock,
    Other,
}

#[derive(Debug)]
pub struct TarFile<'a> {
    pub name: &'a str,
    pub size: usize,
    pub data: &'a [u8],
    /// Full mode including file-type bits (cpio gives them directly; tar's
    /// permission field is OR'd with the type bits implied by typeflag).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub kind: TarKind,
    /// cpio inode number (hardlink fill); 0 for tar.
    pub ino: u64,
}

/// Octal field from a tar header, NUL/space trimmed.
fn tar_octal(b: &[u8]) -> u64 {
    let s = core::str::from_utf8(b).unwrap_or("0");
    u64::from_str_radix(s.trim_matches(|c: char| c == '\0' || c == ' '), 8).unwrap_or(0)
}

/// Parses a raw TAR byte slice and returns a list of files
pub fn parse_tar(archive: &[u8]) -> Vec<TarFile<'_>> {
    let mut files = Vec::new();
    let mut offset = 0;

    while offset + 512 <= archive.len() {
        let header = &archive[offset..offset + 512];

        // A completely empty header block represents end of archive
        if header[0] == 0 {
            break;
        }

        let name_end = header[0..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = core::str::from_utf8(&header[0..name_end]).unwrap_or("unknown");
        // GNU tar prefixes entries with "./" when archiving a directory.
        let name = name.strip_prefix("./").unwrap_or(name);
        // Directory entries conventionally carry a trailing slash; the
        // lookup/dirent walkers compare bare names.
        let name = if name == "/" { name } else { name.trim_end_matches('/') };

        let size_str = core::str::from_utf8(&header[124..135]).unwrap_or("0");
        let size = usize::from_str_radix(size_str.trim_matches(|c: char| c == '\0' || c.is_whitespace()), 8).unwrap_or(0);

        let typeflag = header[156];
        let kind = match typeflag {
            b'0' | 0 => TarKind::Reg,
            b'1' => TarKind::Reg, // hardlink: data lives on the linked entry
            b'2' => TarKind::Symlink,
            b'3' => TarKind::Chr,
            b'4' => TarKind::Blk,
            b'5' => TarKind::Dir,
            b'6' => TarKind::Fifo,
            _ => TarKind::Other,
        };
        let type_bits: u32 = match kind {
            TarKind::Reg => 0o100000,
            TarKind::Dir => 0o40000,
            TarKind::Symlink => 0o120000,
            TarKind::Fifo => 0o010000,
            TarKind::Chr => 0o020000,
            TarKind::Blk => 0o060000,
            TarKind::Sock => 0o140000,
            TarKind::Other => 0,
        };
        let mode = type_bits | (tar_octal(&header[100..108]) as u32 & 0o7777);

        offset += 512;
        let data = if kind == TarKind::Symlink {
            // typeflag '2': the target lives in the header's linkname field
            // (157..257), not in data blocks (size is normally 0). Trim at
            // the first NUL so callers get the exact target.
            let raw = &header[157..257];
            let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            &raw[..len]
        } else {
            &archive[offset..offset + size]
        };

        files.push(TarFile {
            name,
            size,
            data,
            mode,
            uid: tar_octal(&header[108..116]) as u32,
            gid: tar_octal(&header[116..124]) as u32,
            mtime: tar_octal(&header[136..148]),
            kind,
            ino: 0,
        });

        let padding = (512 - (size % 512)) % 512;
        offset += size + padding;
    }

    files
}

/// True if `data` starts with a cpio "newc" magic (070701/070702) — the
/// format Linux initramfs images use, as opposed to our tar legacy.
pub fn is_cpio(data: &[u8]) -> bool {
    data.len() >= 6 && (&data[0..6] == b"070701" || &data[0..6] == b"070702")
}

fn cpio_hex(b: &[u8]) -> u64 {
    let s = core::str::from_utf8(b).unwrap_or("0");
    u64::from_str_radix(s.trim_matches(|c: char| c == '\0' || c.is_whitespace()), 16).unwrap_or(0)
}

/// Parse a cpio "newc" archive into the same TarFile list shape tar uses,
/// so find_vnode/find_initrd_file work unchanged. Unlike the old version,
/// mode/uid/gid/mtime/kind come from the header: symlink entries are
/// distinguishable from regular files, directories are directories, and
/// device/FIFO entries keep their type bits (their payload is empty).
/// Hardlinks (shared ino, data only on the last entry) are filled in from
/// the data-carrying entry.
pub fn parse_cpio(archive: &[u8]) -> Vec<TarFile<'_>> {
    let mut files: Vec<TarFile<'_>> = Vec::new();
    let mut offset = 0usize;
    while offset + 110 <= archive.len() {
        let h = &archive[offset..offset + 110];
        if &h[0..6] != b"070701" && &h[0..6] != b"070702" {
            break;
        }
        let ino = cpio_hex(&h[6..14]);
        let mode = cpio_hex(&h[14..22]) as u32;
        let uid = cpio_hex(&h[22..30]) as u32;
        let gid = cpio_hex(&h[30..38]) as u32;
        let mtime = cpio_hex(&h[46..54]);
        let filesize = cpio_hex(&h[54..62]) as usize;
        let namesize = cpio_hex(&h[94..102]) as usize;
        if namesize == 0 {
            break;
        }
        let name_start = offset + 110;
        let name_end = name_start + namesize - 1;
        if name_end > archive.len() {
            break;
        }
        let name = core::str::from_utf8(&archive[name_start..name_end]).unwrap_or("");
        if name == "TRAILER!!!" {
            break;
        }
        let data_start = (name_start + namesize + 3) & !3;
        if data_start + filesize > archive.len() {
            break;
        }
        let data = &archive[data_start..data_start + filesize];
        let name = name.strip_prefix("./").unwrap_or(name);
        let name = if name == "/" { name } else { name.trim_end_matches('/') };
        let kind = match mode & 0o170000 {
            0o100000 => TarKind::Reg,
            0o040000 => TarKind::Dir,
            0o120000 => TarKind::Symlink,
            0o010000 => TarKind::Fifo,
            0o020000 => TarKind::Chr,
            0o060000 => TarKind::Blk,
            0o140000 => TarKind::Sock,
            _ => TarKind::Other,
        };
        files.push(TarFile { name, size: filesize, data, mode, uid, gid, mtime, kind, ino });
        offset = (data_start + filesize + 3) & !3;
    }
    // Hardlink fill: entries sharing an ino with a data-carrying sibling
    // inherit its bytes (cpio stores the data only on the last link).
    let mut by_ino: alloc::collections::BTreeMap<u64, &[u8]> = alloc::collections::BTreeMap::new();
    for f in files.iter() {
        if !f.data.is_empty() {
            by_ino.insert(f.ino, f.data);
        }
    }
    for f in files.iter_mut() {
        if f.data.is_empty() {
            if let Some(d) = by_ino.get(&f.ino) {
                f.data = d;
                f.size = d.len();
            }
        }
    }
    files
}

pub fn find_initrd_file(path: &str) -> Option<&'static [u8]> {
    let initrd = *INITRD.lock();
    let data = initrd?;
    let search_path = path.strip_prefix("/").unwrap_or(path);
    if is_cpio(data) {
        for f in parse_cpio(data) {
            if f.name == search_path {
                return Some(f.data);
            }
        }
        return None;
    }

    let mut offset = 0;
    while offset + 512 <= data.len() {
        let header = &data[offset..offset + 512];
        if header[0] == 0 {
            break;
        }
        let name_end = header[0..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = core::str::from_utf8(&header[0..name_end]).unwrap_or("");
        let name = name.strip_prefix("./").unwrap_or(name);
        let size_str = core::str::from_utf8(&header[124..135]).unwrap_or("0");
        let size = usize::from_str_radix(size_str.trim_matches(|c: char| c == '\0' || c.is_whitespace()), 8).unwrap_or(0);
        if name == search_path {
            return Some(&data[offset + 512..offset + 512 + size]);
        }
        let padding = (512 - (size % 512)) % 512;
        offset += 512 + size + padding;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn tarify(names: &[&str]) -> Vec<u8> {
        let mut archive = Vec::new();
        for name in names {
            let mut header = [0u8; 512];
            header[0..name.len()].copy_from_slice(name.as_bytes());
            header[124..135].copy_from_slice(b"00000000000");
            header[135] = b'0'; // typeflag '0' = regular file
            archive.extend_from_slice(&header);
        }
        archive.extend_from_slice(&[0u8; 512]);
        archive
    }

    #[test_case]
    fn parse_tar_basic() {
        let archive = tarify(&["./a.txt", "./b.bin"]);
        let files = parse_tar(&archive);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[1].name, "b.bin");
        assert_eq!(files[0].size, 0);
    }

    #[test_case]
    fn parse_tar_empty() {
        let archive = [0u8; 512];
        assert!(parse_tar(&archive).is_empty());
    }

    #[test_case]
    fn parse_tar_with_data() {
        let mut archive = vec![0u8; 512 * 3];
        let mut header = &mut archive[0..512];
        header[0..7].copy_from_slice(b"./x.txt");
        header[124..135].copy_from_slice(b"00000000005");
        header[135] = b'0';
        archive[512..517].copy_from_slice(b"hello");
        archive[512 + 512] = 0; // end marker at second boundary
        let files = parse_tar(&archive);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "x.txt");
        assert_eq!(files[0].size, 5);
        assert_eq!(files[0].data, b"hello");
    }

    #[test_case]
    fn parse_tar_stops_at_zero_padding() {
        // A full header block followed by a zero block (padding between entries)
        let mut archive = vec![0u8; 512];
        archive[0..7].copy_from_slice(b"./z.txt");
        let files = parse_tar(&archive);
        assert!(files.len() >= 1, "file entry followed by zero block parses");
    }

    #[test_case]
    fn parse_tar_metadata() {
        // mode 0600, uid 1000, gid 1000, typeflag '2' (symlink, linkname in
        // the header's 157..257 field), mtime 1_700_000_000.
        let mut archive = vec![0u8; 512 * 2];
        archive[0..5].copy_from_slice(b"./lnk");
        archive[100..108].copy_from_slice(alloc::format!("{:07o}\0", 0o600u32).as_bytes());
        archive[108..116].copy_from_slice(alloc::format!("{:07o}\0", 1000u32).as_bytes()); // uid
        archive[116..124].copy_from_slice(alloc::format!("{:07o}\0", 1000u32).as_bytes()); // gid
        archive[124..135].copy_from_slice(b"00000000000");
        archive[136..148]
            .copy_from_slice(alloc::format!("{:011o}\0", 1_700_000_000u64).as_bytes());
        archive[156] = b'2';
        archive[157..160].copy_from_slice(b"abc");
        let files = parse_tar(&archive);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].kind, TarKind::Symlink);
        assert_eq!(files[0].mode & 0o170000, 0o120000);
        assert_eq!(files[0].mode & 0o777, 0o600);
        assert_eq!((files[0].uid, files[0].gid), (1000, 1000));
        assert_eq!(files[0].mtime, 1_700_000_000);
        assert_eq!(files[0].data, b"abc");
    }

    /// Append one cpio "newc" entry.
    fn cpio_entry(
        out: &mut Vec<u8>,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
        ino: u64,
        data: &[u8],
    ) {
        let mut h = alloc::string::String::from("070701");
        for field in [
            ino,
            mode as u64,
            uid as u64,
            gid as u64,
            1, // nlink
            0, // mtime
            data.len() as u64,
            0, // devmajor
            0, // devminor
            0, // rdevmajor
            0, // rdevminor
            (name.len() + 1) as u64,
            0, // check
        ] {
            h.push_str(&alloc::format!("{:08x}", field));
        }
        out.extend_from_slice(h.as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    #[test_case]
    fn parse_cpio_metadata() {
        let mut a = Vec::new();
        cpio_entry(&mut a, "./dir", 0o040755, 0, 0, 2, b"");
        cpio_entry(&mut a, "./dir/file", 0o100600, 1000, 1000, 3, b"secret");
        cpio_entry(&mut a, "./link", 0o120777, 0, 0, 4, b"dir/file");
        cpio_entry(&mut a, "./fifo", 0o010644, 0, 0, 5, b"");
        // Hardlink pair: same ino, data only on the last entry.
        cpio_entry(&mut a, "./h1", 0o100644, 0, 0, 9, b"");
        cpio_entry(&mut a, "./h2", 0o100644, 0, 0, 9, b"payload");
        cpio_entry(&mut a, "TRAILER!!!", 0, 0, 0, 0, b"");

        let files = parse_cpio(&a);
        assert_eq!(files.len(), 6);
        let get = |n: &str| files.iter().find(|f| f.name == n).unwrap();
        assert_eq!(get("dir").kind, TarKind::Dir);
        assert_eq!(get("dir").mode & 0o170000, 0o040000);
        assert_eq!(get("dir/file").kind, TarKind::Reg);
        assert_eq!(get("dir/file").mode & 0o170000, 0o100000);
        assert_eq!(get("dir/file").mode & 0o777, 0o600);
        assert_eq!((get("dir/file").uid, get("dir/file").gid), (1000, 1000));
        assert_eq!(get("dir/file").data, b"secret");
        assert_eq!(get("link").kind, TarKind::Symlink);
        assert_eq!(get("link").data, b"dir/file");
        assert_eq!(get("fifo").kind, TarKind::Fifo);
        assert_eq!(get("h1").data, b"payload");
    }
}

pub fn find_vnode(path: &str) -> Option<crate::fs::vfs::VNode> {
    if path == "/" || path == "" || path == "." {
        return Some(crate::fs::vfs::VNode::Directory {
            name: alloc::string::String::from("/"),
            cursor: 0,
        });
    }

    let search_path = path
        .strip_prefix("/")
        .or_else(|| path.strip_prefix("./"))
        .unwrap_or(path);
    if search_path == ".." {
        return Some(crate::fs::vfs::VNode::Directory {
            name: alloc::string::String::from("/"),
            cursor: 0,
        });
    }

    // Legacy convenience aliases for the musl loader. KEPT: the staging
    // tree has no `lib/libc.so`-style symlink entries to follow today, so
    // deleting the alias could break an initrd-only boot that relies on it
    // (the deletion gate needs a populated cpio artifact as evidence).
    let canonical_path = match search_path {
        "lib/libc.so"
        | "lib/libm.so"
        | "lib/libm.so.6"
        | "lib/libpthread.so"
        | "lib/librt.so"
        | "lib/libdl.so"
        | "usr/lib/libc.so"
        | "usr/lib/libm.so"
        | "usr/lib/libpthread.so"
        | "usr/lib/librt.so"
        | "usr/lib/libdl.so" => "lib/ld-musl-x86_64.so.1",
        other => other,
    };

    let initrd = *INITRD.lock();
    let data = initrd?;
    // One entry list for both formats. cpio (newc) is what the staging now
    // produces; tar stays readable so an old artifact still boots.
    let entries = if is_cpio(data) {
        parse_cpio(data)
    } else {
        parse_tar(data)
    };

    // Walk the entry list, following symlinks at every component (cpio
    // stores them as S_IFLNK entries whose data is the target; tar as
    // typeflag '2' + linkname). Bounded like the FsNode walk in fs/mod.rs:
    // a loop is ENOENT to the caller.
    let mut cur = alloc::string::String::from(canonical_path);
    for _ in 0..40 {
        match entries.iter().find(|e| e.name == cur.as_str()) {
            Some(e) => match e.kind {
                TarKind::Dir => {
                    return Some(VNode::Directory { name: cur, cursor: 0 });
                }
                TarKind::Symlink => {
                    let raw = e.data;
                    let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    let target = core::str::from_utf8(&raw[..len]).unwrap_or("");
                    if target.is_empty() {
                        return None;
                    }
                    let resolved = if target.starts_with('/') {
                        crate::fs::canonicalize_path("/", target)
                    } else {
                        let parent = match cur.rsplit_once('/') {
                            Some((p, _)) if !p.is_empty() => p,
                            _ => "/",
                        };
                        crate::fs::canonicalize_path(parent, target)
                    };
                    // Entry names are relative to the initrd root (no leading
                    // slash); canonicalize_path returns absolute.
                    cur = alloc::string::String::from(resolved.trim_start_matches('/'));
                }
                _ => {
                    // Reg/Other, and (phase 1) Fifo/Chr/Blk/Sock surface as an
                    // InitrdFile wearing the header's mode bits: stat is
                    // correct, and open on a special one reads EOF. Live FIFOs
                    // are created at runtime by mkfifo (§1 of the design).
                    return Some(VNode::InitrdFile {
                        data: e.data,
                        cursor: 0,
                        mode: e.mode,
                        uid: e.uid,
                        gid: e.gid,
                        mtime_sec: e.mtime,
                    });
                }
            },
            None => {
                // Not an entry itself: a directory if anything lives under
                // it (archives often omit explicit directory entries).
                let dir_prefix = alloc::format!("{}/", cur);
                return if entries.iter().any(|e| e.name.starts_with(&dir_prefix)) {
                    Some(VNode::Directory { name: cur, cursor: 0 })
                } else {
                    None
                };
            }
        }
    }
    None // symlink loop
}

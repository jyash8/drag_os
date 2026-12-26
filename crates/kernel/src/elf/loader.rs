use alloc::{string::String, sync::Arc, vec::Vec};
use goblin::{
    elf::Elf,
    elf64::{
        header::ET_DYN,
        program_header::PT_LOAD,
    },
};
use shared::memory::{
    address::{PAGE_SIZE, VirtAddr, align_down, align_up},
    allocator::FrameAllocator,
    flags::{PageTableFlags, prot_to_flags},
};

use shared::boot::boot_info::HHDM_BASE;

use crate::{
    arch::x86_64::cpu::read_cr3,
    elf::stack::prepare_user_stack,
    fs::vfs::{OpenFile, VNode},
    memory::{
        dsocache,
        space::{map_demand_range, mapper_for, mark_cow},
        vma::{
            Vma, VmaKind, MAP_ANONYMOUS, MAP_PRIVATE, PROT_EXEC, PROT_READ, PROT_WRITE,
        },
    },
    sync::spinlock::SpinLock,
};

fn elf_prot(p_flags: u64) -> u64 {
    let mut p = 0;
    if p_flags & 0x4 != 0 {
        p |= 1;
    }
    if p_flags & 0x2 != 0 {
        p |= 2;
    }
    if p_flags & 0x1 != 0 {
        p |= 4;
    }
    p
}

/// Randomized base offset for ASLR.
/// PIE executables get a random base in the upper user space region.
/// The interpreter gets a small page-aligned random offset.
#[allow(dead_code)]
fn aslr_base_offset() -> u64 {
    // Use the boot RNG seed for per-boot randomness.
    // Fallback to a fixed default if not available.
    unsafe { crate::BOOT_RNG_SEED & 0x3ffffffffffu64 }
}

/// One parsed ELF program header (only the fields the exec loader needs).
#[derive(Clone, Copy)]
pub struct ElfPhdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
}

/// Why reading/parsing an executable image failed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    Unreadable,
    BadElf,
}

/// A file-backed executable image parsed from small reads only.
///
/// The image keeps the `VNode` alive and carries an `OpenFile` wrapper for
/// `VmaKind::File` VMAs: the demand fault path then reads pages from the file
/// through the page cache, with no whole-image buffer in kernel memory.
pub struct ElfImage {
    pub vnode: VNode,
    pub open_file: Arc<SpinLock<OpenFile>>,
    pub file_size: u64,
    pub entry: u64,
    pub is_dyn: bool,
    pub phoff: u64,
    pub phnum: u16,
    pub phentsize: u16,
    pub load_phdrs: Vec<ElfPhdr>,
    pub interp_path: Option<String>,
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3],
        b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

/// Read exactly `buf.len()` bytes at absolute file offset `off` from a regular
/// executable vnode, without changing any cursor.
pub fn read_exact_at(vnode: &VNode, off: u64, buf: &mut [u8]) -> Result<(), ImageError> {
    let mut done = 0usize;
    while done < buf.len() {
        let cur = off.checked_add(done as u64).ok_or(ImageError::BadElf)?;
        let n = match vnode {
            VNode::InitrdFile { data, .. } => {
                let cur = cur as usize;
                if cur >= data.len() {
                    break;
                }
                let take = (data.len() - cur).min(buf.len() - done);
                buf[done..done + take].copy_from_slice(&data[cur..cur + take]);
                take
            }
            VNode::BlockFile { start_sector, size, .. } => {
                let cur = cur as usize;
                if cur >= *size {
                    break;
                }
                let mut bf = VNode::BlockFile {
                    start_sector: *start_sector,
                    size: *size,
                    cursor: cur,
                };
                let take = (*size - cur).min(buf.len() - done);
                match bf.read(&mut buf[done..done + take]) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => return Err(ImageError::Unreadable),
                }
            }
            VNode::FsNode { node, .. } => {
                let cur = cur as usize;
                if cur >= node.size() {
                    break;
                }
                let take = (node.size() - cur).min(buf.len() - done);
                match node.read_at(cur, &mut buf[done..done + take]) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => return Err(ImageError::Unreadable),
                }
            }
            _ => return Err(ImageError::Unreadable),
        };
        if n == 0 {
            break;
        }
        done += n;
    }
    if done == buf.len() {
        Ok(())
    } else {
        Err(ImageError::BadElf)
    }
}

/// Read less than a full buffer at `off` (short read at EOF is fine).
pub fn read_up_to(vnode: &VNode, off: u64, buf: &mut [u8]) -> Result<usize, ImageError> {
    let mut done = 0usize;
    match vnode {
        VNode::InitrdFile { data, .. } => {
            let cur = off as usize;
            if cur < data.len() {
                let take = (data.len() - cur).min(buf.len());
                buf[..take].copy_from_slice(&data[cur..cur + take]);
                done = take;
            }
        }
        VNode::FsNode { node, .. } => {
            let cur = off as usize;
            if cur < node.size() {
                let take = (node.size() - cur).min(buf.len());
                match node.read_at(cur, &mut buf[..take]) {
                    Ok(n) => done = n,
                    Err(_) => return Err(ImageError::Unreadable),
                }
            }
        }
        _ => {
            let mut full = buf;
            let mut cur = off;
            while !full.is_empty() {
                let mut ok = false;
                match vnode {
                    VNode::BlockFile { start_sector, size, .. } => {
                        let c = cur as usize;
                        if c >= *size {
                            break;
                        }
                        let take = (*size - c).min(full.len());
                        let mut bf = VNode::BlockFile {
                            start_sector: *start_sector,
                            size: *size,
                            cursor: c,
                        };
                        match bf.read(&mut full[..take]) {
                            Ok(n) if n > 0 => {
                                done += n;
                                cur += n as u64;
                                full = &mut full[n..];
                                ok = true;
                            }
                            Ok(_) => break,
                            Err(_) => return Err(ImageError::Unreadable),
                        }
                    }
                    _ => return Err(ImageError::Unreadable),
                }
                if !ok {
                    break;
                }
            }
        }
    }
    Ok(done)
}

/// Parse an ELF64 executable/interpreter header and program headers from a
/// vnode using only small reads (header + phdr table + PT_INTERP string).
pub fn parse_elf_image(vnode: VNode, path: &str) -> Result<ElfImage, ImageError> {
    let file_size = vnode.size() as u64;
    if file_size < 64 {
        return Err(ImageError::BadElf);
    }
    let mut eh = [0u8; 64];
    read_exact_at(&vnode, 0, &mut eh)?;
    if &eh[0..4] != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 {
        return Err(ImageError::BadElf);
    }
    let e_type = read_u16(&eh, 16);
    if e_type != 2 && e_type != 3 {
        return Err(ImageError::BadElf);
    }
    let entry = read_u64(&eh, 24);
    let phoff = read_u64(&eh, 32);
    let phentsize = read_u16(&eh, 54);
    let phnum = read_u16(&eh, 56);
    if phnum == 0 || phentsize < 56 || phnum > 512 {
        return Err(ImageError::BadElf);
    }
    let table_size = (phnum as u64)
        .checked_mul(phentsize as u64)
        .ok_or(ImageError::BadElf)?;
    if table_size > 65536 || phoff.checked_add(table_size).map_or(true, |e| e > file_size) {
        return Err(ImageError::BadElf);
    }
    let mut table = Vec::with_capacity(table_size as usize);
    table.resize(table_size as usize, 0u8);
    read_exact_at(&vnode, phoff, &mut table)?;

    let mut load_phdrs = Vec::new();
    let mut interp_ph: Option<ElfPhdr> = None;
    for i in 0..phnum as usize {
        let b = &table[i * phentsize as usize..];
        let ph = ElfPhdr {
            p_type: read_u32(b, 0),
            p_flags: read_u32(b, 4),
            p_offset: read_u64(b, 8),
            p_vaddr: read_u64(b, 16),
            p_filesz: read_u64(b, 32),
            p_memsz: read_u64(b, 40),
        };
        if ph.p_type == 1 {
            if ph.p_filesz > ph.p_memsz {
                return Err(ImageError::BadElf);
            }
            if ph.p_offset.checked_add(ph.p_filesz).map_or(true, |e| e > file_size) {
                return Err(ImageError::BadElf);
            }
            if ph.p_vaddr.checked_add(ph.p_memsz).is_none() {
                return Err(ImageError::BadElf);
            }
            load_phdrs.push(ph);
        } else if ph.p_type == 3 && interp_ph.is_none() {
            interp_ph = Some(ph);
        }
    }
    if load_phdrs.is_empty() {
        return Err(ImageError::BadElf);
    }
    let interp_path = match interp_ph {
        Some(ph) => {
            if ph.p_filesz == 0 || ph.p_filesz > 4096 {
                return Err(ImageError::BadElf);
            }
            if ph.p_offset.checked_add(ph.p_filesz).map_or(true, |e| e > file_size) {
                return Err(ImageError::BadElf);
            }
            let mut buf = Vec::with_capacity(ph.p_filesz as usize);
            buf.resize(ph.p_filesz as usize, 0u8);
            read_exact_at(&vnode, ph.p_offset, &mut buf)?;
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            match core::str::from_utf8(&buf[..end]) {
                Ok(s) if !s.is_empty() => Some(String::from(s)),
                _ => return Err(ImageError::BadElf),
            }
        }
        None => None,
    };
    let open_file = Arc::new(SpinLock::new(OpenFile {
        vnode: vnode.clone(),
        flags: 0,
        path: String::from(path),
    }));
    Ok(ElfImage {
        vnode,
        open_file,
        file_size,
        entry,
        is_dyn: e_type == 3,
        phoff,
        phnum,
        phentsize,
        load_phdrs,
        interp_path,
    })
}

impl ElfImage {
    /// True when the image can be mapped as demand-paged file-backed VMAs.
    /// Rejects malformed congruences and PT_LOAD segments that share a page
    /// (the eager loader handles those); static PIE falls back in `exec.rs`.
    pub fn demand_eligible(&self) -> bool {
        let mut pages: Vec<(u64, u64)> = Vec::with_capacity(self.load_phdrs.len());
        for ph in &self.load_phdrs {
            if ph.p_memsz == 0 {
                continue;
            }
            if ph.p_vaddr.checked_add(ph.p_memsz).is_none() {
                return false;
            }
            if (ph.p_vaddr & (PAGE_SIZE - 1)) != (ph.p_offset & (PAGE_SIZE - 1)) {
                return false;
            }
            let start = align_down(ph.p_vaddr, PAGE_SIZE);
            let end = align_up(ph.p_vaddr + ph.p_memsz, PAGE_SIZE);
            for &(s, e) in &pages {
                if start < e && s < end {
                    return false;
                }
            }
            pages.push((start, end));
        }
        true
    }
}

fn image_vma_insert(vma: Vma) -> bool {
    if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        p.mm.vmas.lock().insert(vma).is_ok()
    } else {
        false
    }
}

fn map_anon_demand_image(
    cr3: shared::memory::address::PhysAddr,
    start: u64,
    end: u64,
    prot: u64,
    allocator: &mut impl FrameAllocator,
) -> bool {
    if start >= end {
        return true;
    }
    let vma = Vma {
        start,
        end,
        prot,
        flags: MAP_PRIVATE | MAP_ANONYMOUS,
        kind: VmaKind::Anonymous,
    };
    if !image_vma_insert(vma) {
        return false;
    }
    map_demand_range(cr3, start, end, prot_to_flags(prot), allocator);
    true
}

/// Map one image's PT_LOAD segments as file-backed demand-paged VMAs (full file
/// pages) plus anonymous demand-zero pages for BSS. A partial last file page is
/// copied eagerly (4 KiB at most) so bytes after `p_filesz` stay zero.
fn map_demand_image(
    img: &ElfImage,
    allocator: &mut impl FrameAllocator,
    base_offset: u64,
) -> Option<(u64, u64, u64)> {
    let cr3 = read_cr3();
    let mut mapper = mapper_for(cr3);
    let entry_vaddr = img.entry.checked_add(base_offset)?;
    let entry_page = align_down(entry_vaddr, PAGE_SIZE);

    let mut phdr_vaddr = base_offset.checked_add(img.phoff)?;
    let mut prev_end_page: Option<u64> = None;

    for ph in &img.load_phdrs {
        if ph.p_memsz == 0 {
            continue;
        }
        let vaddr = ph.p_vaddr.checked_add(base_offset)?;
        let end_addr = vaddr.checked_add(ph.p_memsz)?;
        let start_page = align_down(vaddr, PAGE_SIZE);
        let end_page = align_up(end_addr, PAGE_SIZE);
        let prot = elf_prot(ph.p_flags as u64);
        let file_offset = align_down(ph.p_offset, PAGE_SIZE);

        // Gap before this segment: demand-zero RW, except an entry page that
        // falls in the gap must be RX.
        if let Some(prev_end) = prev_end_page {
            if start_page > prev_end {
                if entry_page >= prev_end && entry_page < start_page {
                    if entry_page > prev_end
                        && !map_anon_demand_image(
                            cr3, prev_end, entry_page, PROT_READ | PROT_WRITE, allocator,
                        )
                    {
                        return None;
                    }
                    if !map_anon_demand_image(
                        cr3,
                        entry_page,
                        entry_page + PAGE_SIZE,
                        PROT_READ | PROT_EXEC,
                        allocator,
                    ) {
                        return None;
                    }
                    if entry_page + PAGE_SIZE < start_page
                        && !map_anon_demand_image(
                            cr3,
                            entry_page + PAGE_SIZE,
                            start_page,
                            PROT_READ | PROT_WRITE,
                            allocator,
                        )
                    {
                        return None;
                    }
                } else if !map_anon_demand_image(
                    cr3, prev_end, start_page, PROT_READ | PROT_WRITE, allocator,
                ) {
                    return None;
                }
            }
        }
        prev_end_page = Some(end_page);

        let file_end = vaddr.checked_add(ph.p_filesz)?;
        let full_end = align_down(file_end, PAGE_SIZE);

        // Fully file-backed pages [start_page, full_end).
        if full_end > start_page {
            let vma = Vma {
                start: start_page,
                end: full_end,
                prot,
                flags: MAP_PRIVATE,
                kind: VmaKind::File {
                    file: img.open_file.clone(),
                    offset: file_offset,
                },
            };
            if !image_vma_insert(vma) {
                return None;
            }
            map_demand_range(cr3, start_page, full_end, prot_to_flags(prot), allocator);
        }

        // Partial last file page (or a segment shorter than one page): copy the
        // file bytes eagerly into a zeroed frame, leaving the BSS tail zero.
        if file_end > full_end && full_end < end_page {
            let page = full_end;
            let dest_off = if page < vaddr {
                (vaddr - page) as usize
            } else {
                0
            };
            let page_seg_start = core::cmp::max(vaddr, page);
            let page_seg_end = core::cmp::min(file_end, page + PAGE_SIZE);
            let copy_len = if page_seg_end > page_seg_start {
                (page_seg_end - page_seg_start) as usize
            } else {
                0
            };
            let seg_off = page_seg_start - vaddr;
            let src_off = ph.p_offset.checked_add(seg_off)?;
            if dest_off + copy_len > PAGE_SIZE as usize {
                return None;
            }
            if !image_vma_insert(Vma {
                start: page,
                end: page + PAGE_SIZE,
                prot,
                flags: MAP_PRIVATE | MAP_ANONYMOUS,
                kind: VmaKind::Anonymous,
            }) {
                return None;
            }
            let phys = allocator.alloc_pages(1, PAGE_SIZE).ok()?;
            let final_flags =
                prot_to_flags(prot) | PageTableFlags::PRESENT | PageTableFlags::USER;
            if mapper
                .map_range(
                    allocator,
                    VirtAddr(page),
                    phys,
                    PAGE_SIZE as usize,
                    final_flags,
                )
                .is_err()
            {
                return None;
            }
            unsafe {
                let dest = (phys + HHDM_BASE.0).as_mut_ptr::<u8>();
                core::ptr::write_bytes(dest, 0, PAGE_SIZE as usize);
                if copy_len > 0 {
                    let buf = core::slice::from_raw_parts_mut(dest.add(dest_off), copy_len);
                    if read_exact_at(&img.vnode, src_off, buf).is_err() {
                        return None;
                    }
                }
            }
        }

        // Pure BSS pages after the file bytes.
        let bss_start = if file_end > full_end {
            full_end + PAGE_SIZE
        } else {
            align_up(file_end, PAGE_SIZE)
        };
        if bss_start < end_page
            && !map_anon_demand_image(cr3, bss_start, end_page, prot, allocator)
        {
            return None;
        }

        if img.phoff >= ph.p_offset && img.phoff < ph.p_offset.saturating_add(ph.p_filesz) {
            phdr_vaddr = vaddr + (img.phoff - ph.p_offset);
        }
    }

    // Entry page outside every PT_LOAD: give it an RX anonymous VMA if the
    // gaps did not already cover it with one.
    let covered = if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        p.mm.vmas.lock().find(entry_page).is_some()
    } else {
        false
    };
    if !covered
        && !map_anon_demand_image(
            cr3,
            entry_page,
            entry_page + PAGE_SIZE,
            PROT_READ | PROT_EXEC,
            allocator,
        )
    {
        return None;
    }

    Some((entry_vaddr, phdr_vaddr, prev_end_page.unwrap_or(0)))
}

/// Map a parsed main image plus optional interpreter using demand paging.
/// Keeps the same base addresses, stack and auxv setup as `load_elf`.
pub fn load_elf_demand(
    main: &ElfImage,
    interp: Option<&ElfImage>,
    allocator: &mut impl FrameAllocator,
    args: &[&str],
    envs: &[&str],
) -> Option<(u64, u64, u64)> {
    let main_base = if main.is_dyn { 0x5555_5555_4000u64 } else { 0 };
    let interp_base = 0x7f00_0000_0000u64;
    let (main_entry, main_phdr, main_end) = map_demand_image(main, allocator, main_base)?;
    crate::dprintln!(
        "[load_elf] demand main_entry={:#x} main_base={:#x} interp={:?}",
        main_entry,
        main_base,
        main.interp_path
    );
    let (final_entry, aux_base, aux_phdr, aux_phnum, aux_phent, aux_entry) =
        if let (Some(_), Some(interp_img)) = (main.interp_path.as_deref(), interp) {
            let (interp_entry, _, _) = map_demand_image(interp_img, allocator, interp_base)?;
            crate::dprintln!(
                "[load_elf] demand interp_entry={:#x} interp_base={:#x}",
                interp_entry,
                interp_base
            );
            (
                interp_entry,
                interp_base,
                main_phdr,
                main.phnum as u64,
                main.phentsize as u64,
                main_entry,
            )
        } else {
            (
                main_entry,
                main_base,
                main_phdr,
                main.phnum as u64,
                main.phentsize as u64,
                main_entry,
            )
        };
    let final_rsp = setup_user_stack(
        aux_base,
        aux_phdr,
        aux_phnum,
        aux_phent,
        aux_entry,
        allocator,
        args,
        envs,
    )?;
    Some((final_entry, final_rsp, main_end))
}

/// Build the initial user stack, map vDSO, and return the initial RSP.
fn setup_user_stack(
    aux_base: u64,
    aux_phdr: u64,
    aux_phnum: u64,
    aux_phent: u64,
    aux_entry: u64,
    allocator: &mut impl FrameAllocator,
    args: &[&str],
    envs: &[&str],
) -> Option<u64> {
    crate::dprintln!("Mapping dynamic user stack...");

    let initial_stack_pages = 4; // Initial 16KB stack
    let initial_stack_size = initial_stack_pages * PAGE_SIZE as usize;

    let stack_top = 0x0000_7FFF_FFFF_F000u64;
    let initial_stack_bottom = stack_top - initial_stack_size as u64;
    let max_stack_size = 8 * 1024 * 1024u64; // 8MB limit
    let stack_limit_bottom = stack_top - max_stack_size;

    if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        let _ = p.mm.vmas.lock().insert(Vma {
            start: stack_limit_bottom,
            end: stack_top,
            prot: PROT_READ | PROT_WRITE,
            flags: MAP_PRIVATE | MAP_ANONYMOUS,
            kind: VmaKind::Stack,
        });
    }

    let mut mapper = mapper_for(read_cr3());
    let stack_phys = allocator.alloc_pages(initial_stack_pages, PAGE_SIZE).ok()?;
    let stack_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER;

    if let Err(e) = mapper.map_range(
        allocator,
        VirtAddr(initial_stack_bottom),
        stack_phys,
        initial_stack_size,
        stack_flags,
    ) {
        crate::dprintln!("[load_elf] stack map_range failed: {:?}", e);
        return None;
    }

    let random_ptr = stack_top - 16;
    unsafe {
        core::ptr::write_bytes(random_ptr as *mut u8, 0x42, 16);
    }

    // vDSO + shared time page (non-fatal if unavailable: auxv zeroes
    // make glibc fall back to syscall timekeeping).
    if !crate::vdso::map_into_current_space(allocator) {
        crate::dprintln!("[vdso] mapping failed; auxv will carry null");
    }

    Some(unsafe {
        prepare_user_stack(
            random_ptr,
            args,
            envs,
            aux_phdr,
            aux_phent,
            aux_phnum,
            aux_entry,
            random_ptr,
            aux_base,
        )
    })
}

/// Loads a single ELF image's PT_LOAD segments into the current address space
/// at `base_offset`, caching pages in the DSO cache if `interp_inode` is Some.
/// Returns (entry_vaddr, phdr_vaddr).
fn load_image(
    file_data: &[u8],
    allocator: &mut impl FrameAllocator,
    base_offset: u64,
    interp_inode: Option<u64>,
) -> Option<(u64, u64, u64)> {
    let elf = match Elf::parse(file_data) {
        Ok(elf) => elf,
        Err(e) => {
            crate::println!("Error while loading elf file: {}", e);
            return None;
        }
    };

    let mut mapper = mapper_for(read_cr3());
    let phoff = elf.header.e_phoff;
    let mut phdr_vaddr = base_offset + phoff;
    let mut prot_updates: alloc::vec::Vec<(u64, PageTableFlags, bool)> = alloc::vec::Vec::new();

    let mut prev_end_page: Option<u64> = None;

    for phdr in &elf.program_headers {
        if phdr.p_type == PT_LOAD {
            let vaddr = phdr.p_vaddr + base_offset;
            let memsz = phdr.p_memsz as usize;
            let filesz = phdr.p_filesz as usize;

            let start_page = align_down(vaddr, PAGE_SIZE);
            let end_page = align_up(vaddr + memsz as u64, PAGE_SIZE);
            let _size_to_map = (end_page - start_page) as usize;
            let prot = elf_prot(phdr.p_flags as u64);

            if let Some(prev_end) = prev_end_page {
                if start_page > prev_end {
                    // Register gap between PT_LOAD segments for dynamic linker malloc donation
                    let gap_vma = Vma {
                        start: prev_end,
                        end: start_page,
                        prot: crate::memory::vma::PROT_READ | crate::memory::vma::PROT_WRITE,
                        flags: MAP_PRIVATE | crate::memory::vma::MAP_ANONYMOUS,
                        kind: VmaKind::Anonymous,
                    };
                    if let Some(t) = crate::tasks::current_thread() {
                        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                        let _ = p.mm.vmas.lock().insert(gap_vma);
                    }
                    crate::memory::space::map_demand_range(
                        read_cr3(),
                        prev_end,
                        start_page,
                        PageTableFlags::USER | PageTableFlags::WRITABLE,
                        allocator,
                    );
                }
            }
            prev_end_page = Some(end_page);

            // Record VMA for the loaded segment
            let vma = Vma {
                start: start_page,
                end: end_page,
                prot,
                flags: MAP_PRIVATE,
                kind: if let Some(inode) = interp_inode {
                    VmaKind::MappedFile {
                        inode,
                        offset: phdr.p_offset,
                    }
                } else {
                    VmaKind::Anonymous
                },
            };
            if let Some(t) = crate::tasks::current_thread() {
                let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                let _ = p.mm.vmas.lock().insert(vma);
            }

            if let Some(inode) = interp_inode {
                let is_writable = (prot & 2) != 0;
                // Map page-by-page consulting DSO cache only for read-only segments
                let mut curr_vaddr = start_page;
                while curr_vaddr < end_page {
                    let page_idx = (curr_vaddr - start_page) / PAGE_SIZE;
                    let file_page_off = align_down(phdr.p_offset + page_idx * PAGE_SIZE, PAGE_SIZE);
                    let final_flags = prot_to_flags(prot)
                        | PageTableFlags::PRESENT
                        | PageTableFlags::USER
                        | if is_writable { PageTableFlags::NONE } else { PageTableFlags::FILE_CACHE };
                    let load_flags = final_flags | PageTableFlags::WRITABLE;

                    if mapper.translate(VirtAddr(curr_vaddr)).is_some() {
                        // Shared segment-boundary page: an earlier PT_LOAD
                        // iteration already mapped a frame here. Copy this
                        // segment's slice via the VA into that frame (no
                        // zeroing — the earlier segment's bytes on this
                        // page must survive; no retain — the cache entry
                        // for this page was made by that iteration).
                        let page_start_in_seg = if curr_vaddr < vaddr {
                            0
                        } else {
                            (curr_vaddr - vaddr) as usize
                        };
                        let page_end_in_seg = ((curr_vaddr + PAGE_SIZE) - vaddr) as usize;
                        let copy_start = page_start_in_seg.min(filesz);
                        let copy_end = page_end_in_seg.min(filesz);
                        if copy_end > copy_start {
                            let dest_page_offset = if curr_vaddr < vaddr {
                                (vaddr - curr_vaddr) as usize
                            } else {
                                0
                            };
                            unsafe {
                                let dest = curr_vaddr as *mut u8;
                                let src_offset = phdr.p_offset as usize + copy_start;
                                let src = file_data[src_offset..src_offset + (copy_end - copy_start)].as_ptr();
                                core::ptr::copy_nonoverlapping(src, dest.add(dest_page_offset), copy_end - copy_start);
                            }
                        }
                        prot_updates.push((curr_vaddr, final_flags, false));
                    } else if !is_writable && let Some(cached_frame) = dsocache::lookup_and_retain(inode, file_page_off) {
                        let _ = mapper.map_range(
                            allocator,
                            VirtAddr(curr_vaddr),
                            cached_frame,
                            PAGE_SIZE as usize,
                            load_flags,
                        );
                        prot_updates.push((curr_vaddr, final_flags, false));
                    } else {
                        // Allocate fresh frame and fill it via its HHDM
                        // alias BEFORE installing any PTE. The old order
                        // (map PTE -> copy -> retain -> dealloc loser)
                        // left this process's PTE pointing at a frame the
                        // DSO retain race had just freed when a concurrent
                        // exec of the same library won the cache insert —
                        // the freed frame could be re-handed-out as a
                        // page-table/heap page under the victim's live PTE.
                        // Mirror filemmap.rs: copy, retain (canonical
                        // wins), dealloc loser, then install exactly once.
                        let phys_frame = allocator.alloc_pages(1, PAGE_SIZE).unwrap();

                        // Copy segment bytes into page
                        let page_start_in_seg = if curr_vaddr < vaddr {
                            0
                        } else {
                            (curr_vaddr - vaddr) as usize
                        };
                        let page_end_in_seg = ((curr_vaddr + PAGE_SIZE) - vaddr) as usize;
                        let copy_start = page_start_in_seg.min(filesz);
                        let copy_end = page_end_in_seg.min(filesz);

                        unsafe {
                            let dest = (phys_frame + HHDM_BASE.0).as_mut_ptr::<u8>();
                            core::ptr::write_bytes(dest, 0, PAGE_SIZE as usize);
                            if copy_end > copy_start {
                                let src_offset = phdr.p_offset as usize + copy_start;
                                let src = file_data[src_offset..src_offset + (copy_end - copy_start)].as_ptr();
                                let dest_page_offset = if curr_vaddr < vaddr {
                                    (vaddr - curr_vaddr) as usize
                                } else {
                                    0
                                };
                                core::ptr::copy_nonoverlapping(src, dest.add(dest_page_offset), copy_end - copy_start);
                            }
                        }

                        let mut install_frame = phys_frame;
                        if !is_writable {
                            // Register read-only pages in DSO cache; the
                            // canonical frame (ours or the race winner's,
                            // whose bytes are identical) is installed below.
                            let canonical = dsocache::retain(inode, file_page_off, phys_frame, None);
                            if canonical != phys_frame {
                                allocator.dealloc_pages(phys_frame, 1);
                            }
                            install_frame = canonical;
                        }
                        let _ = mapper.map_range(
                            allocator,
                            VirtAddr(curr_vaddr),
                            install_frame,
                            PAGE_SIZE as usize,
                            load_flags,
                        );

                        prot_updates.push((curr_vaddr, final_flags, false));
                    }
                    curr_vaddr += PAGE_SIZE;
                }
            } else {
                // Regular binary segment loading, page-by-page so adjacent PT_LOAD
                // segments sharing a 4 KiB boundary page don't panic with
                // AlreadyMapped. The segment copy is ALSO done per-page: a single
                // `copy_nonoverlapping(file, dest=vaddr, filesz)` faults whenever a
                // page in the range was mapped through the `update_prot_4k` fallback
                // below (which only adjusts an existing PTE and cannot install a
                // backing frame on a page that has none). Concretely, an epiphany
                // subprocess exec hit a supervisor page fault (err=11) writing to a
                // not-present page inside load_image's memcpy. Copying one page at a
                // time, clipped to filesz, and only into a page we know we mapped, is
                // the same shape the DSO-cache/interp branch already uses and cannot
                // touch an unmapped page.
                let final_flags =
                    prot_to_flags(prot) | PageTableFlags::PRESENT | PageTableFlags::USER;
                let load_flags = final_flags | PageTableFlags::WRITABLE;
                for page in (start_page..end_page).step_by(PAGE_SIZE as usize) {
                    let phys = allocator.alloc_pages(1, PAGE_SIZE).unwrap();
                    if mapper
                        .map_range(
                            allocator,
                            VirtAddr(page),
                            phys,
                            PAGE_SIZE as usize,
                            load_flags,
                        )
                        .is_ok()
                    {
                        // Page freshly mapped: zero it, then copy this page's slice
                        // of the segment (may be a partial leading/trailing page, or
                        // a pure-BSS page with no file bytes at all).
                        let page_start_in_seg = if page < vaddr {
                            0
                        } else {
                            (page - vaddr) as usize
                        };
                        let page_end_in_seg = ((page + PAGE_SIZE) - vaddr) as usize;
                        let copy_start = page_start_in_seg.min(filesz);
                        let copy_end = page_end_in_seg.min(filesz);
                        unsafe {
                            let dest = page as *mut u8;
                            core::ptr::write_bytes(dest, 0, PAGE_SIZE as usize);
                            if copy_end > copy_start {
                                let src_offset = phdr.p_offset as usize + copy_start;
                                let src = file_data[src_offset..src_offset + (copy_end - copy_start)].as_ptr();
                                let dest_page_off = if page < vaddr {
                                    (vaddr - page) as usize
                                } else {
                                    0
                                };
                                core::ptr::copy_nonoverlapping(src, dest.add(dest_page_off), copy_end - copy_start);
                            }
                        }
                        prot_updates.push((page, final_flags, false));
                    } else {
                        // Already mapped (shared boundary page): the earlier
                        // segment wrote only its own slice — copy this
                        // segment's slice via the VA (NO zeroing: the earlier
                        // segment's bytes on this page must survive), then
                        // adjust protection. Skipping the copy here silently
                        // lost this segment's head bytes on shared pages.
                        allocator.dealloc_pages(phys, 1);
                        let page_start_in_seg = if page < vaddr {
                            0
                        } else {
                            (page - vaddr) as usize
                        };
                        let page_end_in_seg = ((page + PAGE_SIZE) - vaddr) as usize;
                        let copy_start = page_start_in_seg.min(filesz);
                        let copy_end = page_end_in_seg.min(filesz);
                        if copy_end > copy_start {
                            let dest_page_off = if page < vaddr {
                                (vaddr - page) as usize
                            } else {
                                0
                            };
                            unsafe {
                                let dest = page as *mut u8;
                                let src_offset = phdr.p_offset as usize + copy_start;
                                let src = file_data[src_offset..src_offset + (copy_end - copy_start)].as_ptr();
                                core::ptr::copy_nonoverlapping(src, dest.add(dest_page_off), copy_end - copy_start);
                            }
                        }
                        let _ = mapper.update_prot_4k(VirtAddr(page), load_flags);
                    }
                }
            }

            if phoff >= phdr.p_offset && phoff < phdr.p_offset + phdr.p_filesz {
                phdr_vaddr = (phdr.p_vaddr + base_offset) + (phoff - phdr.p_offset);
            }
        }
    }

    // Process RELA relocations for static PIE binaries before stripping WRITABLE.
    // Dynamically-linked binaries (with PT_INTERP) and the dynamic linker itself
    // perform their own relocations in userspace.
    if elf.header.e_type == 3 /* ET_DYN */ && elf.interpreter.is_none() && interp_inode.is_none() {
        apply_relocations(&elf, base_offset);
    }

// Ensure the entry point page is present and executable even if it falls
    // in a gap between PT_LOAD segments (which are mapped demand-paged RW only).
    let entry_vaddr = elf.entry + base_offset;
    let entry_page = align_down(entry_vaddr, PAGE_SIZE);
    let mut entry_in_segment = false;
    let mut entry_seg_prot = 0u64;
    for phdr in &elf.program_headers {
        if phdr.p_type == PT_LOAD {
            let seg_start = phdr.p_vaddr + base_offset;
            let seg_end = seg_start + phdr.p_memsz as u64;
            if entry_vaddr >= seg_start && entry_vaddr < seg_end {
                entry_in_segment = true;
                entry_seg_prot = elf_prot(phdr.p_flags as u64);
                break;
            }
        }
    }
    let entry_flags = if entry_in_segment {
        prot_to_flags(entry_seg_prot)
    } else {
        // Make the entry page RX: prot_to_flags strips NO_EXECUTE so the page
        // becomes executable when update_prot_4k clears it; add USER so the page
        // is user-mappable (the segment mapping already set USER).
        prot_to_flags(1) // PROT_READ → USER|WRITABLE via update_prot_4k, NO_EXECUTE cleared → executable
    };
    prot_updates.push((entry_page, entry_flags | PageTableFlags::PRESENT, false));

    // Now apply final page protections.
    for (page_vaddr, final_flags, cow) in prot_updates {
        let _ = mapper.update_prot_4k(VirtAddr(page_vaddr), final_flags);
        if cow {
            mark_cow(page_vaddr, shared::boot::boot_info::HHDM_BASE.0);
        }
    }

    Some((elf.entry + base_offset, phdr_vaddr, prev_end_page.unwrap_or(0)))
}

/// Applies RELA relocations for a loaded ELF image.
/// Handles R_X86_64_RELATIVE (type 8) and R_X86_64_64/GLOB_DAT/JUMP_SLOT.
/// Processes both DT_RELA and DT_JMPREL tables before RELRO is applied.
fn apply_relocations(elf: &Elf, base: u64) {
    let dyn_phdr = match elf.program_headers.iter().find(|p| p.p_type == goblin::elf::program_header::PT_DYNAMIC) {
        Some(p) => p,
        None => return,
    };

    let dyn_vaddr = dyn_phdr.p_vaddr + base;
    let dyn_sz = dyn_phdr.p_memsz as usize;
    let dyn_count = dyn_sz / 16;

    let mut rela_vaddr = 0u64;
    let mut rela_sz = 0u64;
    let mut jmprel_vaddr = 0u64;
    let mut jmprel_sz = 0u64;

    for i in 0..dyn_count {
        let off = dyn_vaddr as usize + i * 16;
        let tag = unsafe { core::ptr::read_volatile(off as *const u64) };
        let val = unsafe { core::ptr::read_volatile((off + 8) as *const u64) };
        match tag {
            7 => rela_vaddr = val,    // DT_RELA
            8 => rela_sz = val,        // DT_RELASZ
            23 => jmprel_vaddr = val,  // DT_JMPREL
            2 => jmprel_sz = val,      // DT_PLTRELSZ
            _ => {}
        }
    }

    // Helper to apply a single RELA table.
    let apply_table = |table_vaddr: u64, table_sz: u64| {
        if table_vaddr == 0 || table_sz == 0 {
            return;
        }
        let count = table_sz as usize / 24;
        for i in 0..count {
            let off = (table_vaddr + base) as usize + i * 24;
            let r_offset = unsafe { core::ptr::read_volatile(off as *const u64) };
            let r_info = unsafe { core::ptr::read_volatile((off + 8) as *const u64) };
            let r_addend = unsafe { core::ptr::read_volatile((off + 16) as *const i64) };
            let r_type = (r_info & 0xffffffff) as u32;
            let target_vaddr = r_offset + base;
            match r_type {
                8 => unsafe {
                    core::ptr::write_volatile(target_vaddr as *mut u64, base.wrapping_add(r_addend as u64));
                },
                6 | 7 | 1 if (r_info >> 32) == 0 => unsafe {
                    core::ptr::write_volatile(target_vaddr as *mut u64, base.wrapping_add(r_addend as u64));
                },
                _ => {}
            }
        }
    };

    apply_table(rela_vaddr, rela_sz);
    apply_table(jmprel_vaddr, jmprel_sz);
}

pub fn load_elf(
    file_data: &[u8],
    _file_inode: Option<u64>,
    interp_data: Option<&[u8]>,
    interp_inode: Option<u64>,
    allocator: &mut impl FrameAllocator,
    args: &[&str],
    envs: &[&str],
) -> Option<(u64, u64, u64)> {
    let elf = match Elf::parse(file_data) {
        Ok(elf) => elf,
        Err(e) => {
            crate::println!("Error while loading elf file: {}", e);
            return None;
        }
    };
    let main_base = if elf.header.e_type == ET_DYN {
        0x5555_5555_4000u64
    } else {
        0
    };

    let interp_base = 0x7f00_0000_0000u64;

    let (main_entry, main_phdr, main_end) = load_image(file_data, allocator, main_base, None)?;
    crate::dprintln!("[load_elf] main_entry={:#x} main_base={:#x} interp={:?}", main_entry, main_base, elf.interpreter);

    let (final_entry, aux_base, aux_phdr, aux_phnum, aux_phent, aux_entry) =
        if let (Some(_interp), Some(interp_data), Some(interp_inode)) =
            (elf.interpreter, interp_data, interp_inode)
        {
            let (interp_entry, _, _) = load_image(interp_data, allocator, interp_base, Some(interp_inode))?;
            crate::dprintln!("[load_elf] interp_entry={:#x} interp_base={:#x}", interp_entry, interp_base);
            (
                interp_entry,
                interp_base,
                main_phdr,
                elf.header.e_phnum as u64,
                elf.header.e_phentsize as u64,
                main_entry,
            )
        } else {
            crate::dprintln!("[load_elf] no interp, final=main {:#x}", main_entry);
            (
                main_entry,
                main_base,
                main_phdr,
                elf.header.e_phnum as u64,
                elf.header.e_phentsize as u64,
                main_entry,
            )
        };
    crate::dprintln!("[load_elf] final_entry={:#x} aux_base={:#x}", final_entry, aux_base);

    crate::dprintln!("Mapping dynamic user stack...");

    let initial_stack_pages = 4; // Initial 16KB stack
    let initial_stack_size = initial_stack_pages * PAGE_SIZE as usize;

    let stack_top = 0x0000_7FFF_FFFF_F000u64;
    let initial_stack_bottom = stack_top - initial_stack_size as u64;
    let max_stack_size = 8 * 1024 * 1024u64; // 8MB limit
    let stack_limit_bottom = stack_top - max_stack_size;

    // Register Stack VMA for dynamic growth
    if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        let _ = p.mm.vmas.lock().insert(Vma {
            start: stack_limit_bottom,
            end: stack_top,
            prot: crate::memory::vma::PROT_READ | crate::memory::vma::PROT_WRITE,
            flags: crate::memory::vma::MAP_PRIVATE | crate::memory::vma::MAP_ANONYMOUS,
            kind: VmaKind::Stack,
        });
    }

    let mut mapper = mapper_for(read_cr3());
    let stack_phys = allocator.alloc_pages(initial_stack_pages, PAGE_SIZE).unwrap();
    let stack_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER;

    // Fail the load instead of panicking. `load_image` runs with the caller's
    // `FRAME_ALLOCATOR` guard held; a `panic!` here would never return, so the
    // guard would never be dropped and the panicking core would halt holding
    // FRAME_ALLOCATOR -- every other core then spins 200M times and panics
    // with `SPIN DEADLOCK (FRAME_ALLOCATOR)`. Propagating the error lets
    // `exec` drop the guard and report `LoadError::BadElf`.
    if let Err(e) = mapper.map_range(
        allocator,
        VirtAddr(initial_stack_bottom),
        stack_phys,
        initial_stack_size,
        stack_flags,
    ) {
        crate::dprintln!("[load_elf] stack map_range failed: {:?}", e);
        return None;
    }

    let random_ptr = stack_top - 16;
    unsafe {
        core::ptr::write_bytes(random_ptr as *mut u8, 0x42, 16);
    }

    // vDSO + shared time page (non-fatal if unavailable: auxv zeroes
    // make glibc fall back to syscall timekeeping).
    if !crate::vdso::map_into_current_space(allocator) {
        crate::dprintln!("[vdso] mapping failed; auxv will carry null");
    }

    let final_rsp = unsafe {
        prepare_user_stack(
            random_ptr,
            args,
            envs,
            aux_phdr,
            aux_phent,
            aux_phnum,
            aux_entry,
            random_ptr,
            aux_base,
        )
    };

    Some((final_entry, final_rsp, main_end))
}

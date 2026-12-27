//! A move is still two approved operations. Publish a distinct new file first,
//! then let the existing mirror recheck and version the old one.
use super::*;
use std::collections::BTreeMap;

const MAX_CANDIDATES: usize = 4096;
const MAX_PAIRS: usize = 1024;
const BYTE_BUDGET: u64 = 256 * 1024 * 1024;

fn fingerprint(
    root: &Path,
    entry: &FileEntry,
    ctrl: &Control,
    buffer: &mut [u8],
) -> io::Result<blake3::Hash> {
    let path = checked_path(root, &entry.relative, false)?;
    let (mut file, meta) = open_read_meta(&path)?;
    entry.file.check(&meta)?;
    check_single_link(&file)?;
    if let Some(hash) = entry.file.digest.as_deref() {
        return Ok(*hash);
    }
    ctrl.current(&entry.relative.to_string_lossy());
    let hash = digest(&mut file, buffer, ctrl)?;
    entry.file.check(&file.metadata()?)?;
    Ok(hash)
}

pub(super) fn identify(plan: &mut Plan, ctrl: &Control, buffer: &mut Vec<u8>) -> io::Result<()> {
    if plan.quarantine_count() == plan.operations.len()
        || !planning::local_disk(&plan.source)
        || !planning::local_disk(&plan.target)
    {
        return Ok(());
    }
    // A duplicate on either side invalidates the whole size/time bucket.
    // Never truncate the index and then mistake a duplicate for a unique match.
    let mut groups = BTreeMap::<_, [Option<usize>; 2]>::new();
    let mut candidates = 0;
    for (i, op) in plan.operations.iter().enumerate() {
        ctrl.check()?;
        let side = match op {
            Operation::Copy(e) if e.previous.is_none() => 0,
            Operation::Delete(_) => 1,
            _ => continue,
        };
        let state = &op.entry().file;
        if state.size == 0 || state.size > BYTE_BUDGET {
            continue;
        }
        candidates += 1;
        if candidates > MAX_CANDIDATES {
            return Ok(());
        }
        let slot = &mut groups.entry((state.size, state.modified)).or_default()[side];
        *slot = Some(if slot.is_some() { usize::MAX } else { i });
    }
    let mut budget = BYTE_BUDGET;
    let mut checked = 0;
    for ((size, _), pair) in groups {
        ctrl.check()?;
        let [Some(new), Some(old)] = pair else {
            continue;
        };
        if new == usize::MAX || old == usize::MAX {
            continue;
        }
        if checked == MAX_PAIRS || size > budget {
            break;
        }
        budget -= size;
        checked += 1;
        if buffer.is_empty() {
            buffer.resize(BUFFER, 0);
        }
        let mut matches = || -> io::Result<Option<blake3::Hash>> {
            let a = fingerprint(&plan.source, plan.operations[new].entry(), ctrl, buffer)?;
            let b = fingerprint(&plan.target, plan.operations[old].entry(), ctrl, buffer)?;
            Ok((a == b).then_some(a))
        };
        // A locked file, hard link or ambiguous identity uses normal copy and
        // quarantine semantics. Cancellation is never treated as a missed match.
        let Ok(Some(hash)) = matches() else {
            ctrl.check()?;
            continue;
        };
        for (index, other) in [(new, old), (old, new)] {
            let entry = match &mut plan.operations[index] {
                Operation::Copy(entry) | Operation::Delete(entry) => entry,
                _ => unreachable!(),
            };
            entry.file.digest = Some(Box::new(hash));
            plan.rename_pairs.insert(index, other);
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn block_clone_available(root: &Path) -> bool {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::{
        Storage::FileSystem::GetVolumeInformationW,
        System::SystemServices::FILE_SUPPORTS_BLOCK_REFCOUNTING,
    };
    let Some(Component::Prefix(prefix)) = root.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    let mut flags = 0;
    // SAFETY: only the flags output is requested.
    let ok = unsafe {
        GetVolumeInformationW(
            drive.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    ok != 0 && flags & FILE_SUPPORTS_BLOCK_REFCOUNTING != 0
}

#[cfg(windows)]
pub(super) fn open_original(plan: &Plan, index: usize, input: &File) -> Option<File> {
    let old = *plan.rename_pairs.get(&index)?;
    let Operation::Delete(entry) = plan.operations.get(old)? else {
        return None;
    };
    check_single_link(input).ok()?;
    let path = checked_path(&plan.target, &entry.relative, false).ok()?;
    let (file, meta) = open_read_meta(&path).ok()?;
    entry.file.check(&meta).ok()?;
    check_single_link(&file).ok()?;
    Some(file)
}

#[cfg(windows)]
pub(super) fn clone_block(old: &File, out: &File, offset: u64) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        Ioctl::{DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE},
        IO::DeviceIoControl,
    };
    if out.set_len(offset + BUFFER as u64).is_err() {
        return false;
    }
    let range = DUPLICATE_EXTENTS_DATA {
        FileHandle: old.as_raw_handle(),
        SourceFileOffset: offset as i64,
        TargetFileOffset: offset as i64,
        ByteCount: BUFFER as i64,
    };
    let mut returned = 0;
    // SAFETY: synchronous operation with both file handles alive. The target
    // is our exclusive temporary file; the old path stays intact for recovery.
    let ok = unsafe {
        DeviceIoControl(
            out.as_raw_handle(),
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            std::ptr::addr_of!(range).cast(),
            std::mem::size_of_val(&range) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    ok != 0
}

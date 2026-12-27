//! Copy only discretionary access rules. Existing directories, owners and
//! audit rules are never modified. Keep the copied DACL protected so a
//! permissive destination parent cannot silently grant extra access.
use super::*;
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::ERROR_INSUFFICIENT_BUFFER,
    Security::{
        GetKernelObjectSecurity, GetSecurityDescriptorDacl, SetKernelObjectSecurity,
        SetSecurityDescriptorControl, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES, SE_DACL_PROTECTED,
    },
    Storage::FileSystem::{
        CreateDirectoryW, GetVolumeInformationByHandleW, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL,
    },
    System::SystemServices::FILE_PERSISTENT_ACLS,
};

fn acl_error(stage: &str, error: io::Error) -> io::Error {
    invalid(format!(
        "{stage}失败，请检查访问权限或关闭复制权限选项。{error}"
    ))
}

// GetKernelObjectSecurity returns a self-relative security descriptor. Keep
// the backing buffer DWORD aligned and alive until the consuming call returns.
struct Descriptor(Vec<u32>);

impl Descriptor {
    fn ptr(&mut self) -> PSECURITY_DESCRIPTOR {
        self.0.as_mut_ptr().cast()
    }

    fn read(file: &File) -> io::Result<Self> {
        let mut sd = Self(vec![0; 128]);
        let mut required = 0;
        // SAFETY: the source handle stays open, the buffer size is supplied
        // in bytes, and the DACL pointer is inspected only on success.
        unsafe {
            loop {
                let bytes = (sd.0.len() * 4) as u32;
                if GetKernelObjectSecurity(
                    file.as_raw_handle(),
                    DACL_SECURITY_INFORMATION,
                    sd.ptr(),
                    bytes,
                    &mut required,
                ) != 0
                {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
                    || required <= bytes
                    || required > 1024 * 1024
                {
                    return Err(acl_error("读取源访问权限", error));
                }
                sd.0.resize(required.div_ceil(4) as usize, 0);
            }
            let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
            if GetSecurityDescriptorDacl(sd.ptr(), &mut present, &mut acl, &mut defaulted) == 0
                || present == 0
                || acl.is_null()
            {
                return Err(invalid("源访问权限为空，已阻止创建允许任何人访问的副本"));
            }
            if SetSecurityDescriptorControl(sd.ptr(), SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                return Err(acl_error("准备源访问权限", io::Error::last_os_error()));
            }
        }
        Ok(sd)
    }
}

pub(super) fn copy_file(source: &File, staged: &File) -> io::Result<()> {
    let mut sd = Descriptor::read(source)?;
    // SAFETY: this is our exclusive, checked temporary file, before any
    // existing destination has been moved. Only the DACL is applied.
    if unsafe {
        SetKernelObjectSecurity(staged.as_raw_handle(), DACL_SECURITY_INFORMATION, sd.ptr())
    } == 0
    {
        return Err(acl_error("设置文件访问权限", io::Error::last_os_error()));
    }
    Ok(())
}

fn directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| acl_error("读取目录访问权限", e))?;
    let meta = file.metadata()?;
    if !meta.is_dir() || is_link(&meta) {
        return Err(stale());
    }
    Ok(file)
}

#[cfg(test)]
pub(super) fn inspect(path: &Path) -> (bool, Vec<u8>) {
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAclInformation, GetSecurityDescriptorControl, ACL_SIZE_INFORMATION,
    };
    let file = if path.is_dir() {
        directory(path).unwrap()
    } else {
        File::open(path).unwrap()
    };
    let mut sd = Descriptor(vec![0; 16384]);
    let (mut length, mut revision, mut bits) = (0, 0, 0);
    let (mut present, mut acl, mut defaulted) = (0, null_mut(), 0);
    let mut size = ACL_SIZE_INFORMATION::default();
    // SAFETY: all pointers remain valid for the duration of the checks and
    // the ACL is copied into an owned vector before the descriptor is dropped.
    unsafe {
        assert_ne!(
            GetKernelObjectSecurity(
                file.as_raw_handle(),
                DACL_SECURITY_INFORMATION,
                sd.ptr(),
                65536,
                &mut length
            ),
            0
        );
        assert_ne!(
            GetSecurityDescriptorControl(sd.ptr(), &mut bits, &mut revision),
            0
        );
        assert_ne!(
            GetSecurityDescriptorDacl(sd.ptr(), &mut present, &mut acl, &mut defaulted),
            0
        );
        assert!(!acl.is_null());
        assert_ne!(
            GetAclInformation(
                acl,
                (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation
            ),
            0
        );
        let raw = std::slice::from_raw_parts(acl.cast::<u8>(), size.AclBytesInUse as usize);
        (bits & SE_DACL_PROTECTED != 0, raw[8..].to_vec())
    }
}

fn check_volume(path: &Path) -> io::Result<()> {
    let dir = directory(path)?;
    let mut flags = 0;
    // SAFETY: the handle stays open and unused output buffers are null.
    if unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    } == 0
    {
        return Err(acl_error(
            "检查文件系统权限支持",
            io::Error::last_os_error(),
        ));
    }
    if flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(invalid("文件系统不支持持久访问权限，请关闭复制权限选项"));
    }
    Ok(())
}

fn ensure_directory(source: &Path, target: &Path) -> io::Result<()> {
    if let Some(meta) = metadata(target)? {
        return if meta.is_dir() { Ok(()) } else { Err(stale()) };
    }
    let mut sd = Descriptor::read(&directory(source)?)?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.ptr(),
        bInheritHandle: 0,
    };
    let name: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: both name and sd outlive this call. Set the DACL at creation,
    // never on an existing directory or after a concurrent worker won a race.
    if unsafe { CreateDirectoryW(name.as_ptr(), &security) } == 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(acl_error("按源访问权限创建目录", error));
        }
    }
    check_dir(target, false)
}

pub(super) fn prepare_roots(source: &Path, target: &Path, ctrl: &Control) -> io::Result<()> {
    check_volume(source)?;
    if root(target)? != target {
        return Err(stale());
    }
    if metadata(target)?.is_none() {
        let parent = target.parent().ok_or_else(stale)?;
        prepare_root(parent)?;
        check_volume(parent)?;
        ctrl.check()?;
        ensure_directory(source, target)?;
    } else {
        check_volume(target)?;
    }
    Ok(())
}

pub(super) fn prepare_parents(
    source: &Path,
    target: &Path,
    relative: &Path,
    ctrl: &Control,
) -> io::Result<()> {
    let mut src = source.to_path_buf();
    let mut dst = target.to_path_buf();
    check_dir(target, false)?;
    // checked_path already validated all components while opening the source.
    for parent in relative.parent().ok_or_else(stale)?.components() {
        ctrl.check()?;
        src.push(parent);
        dst.push(parent);
        ensure_directory(&src, &dst)?;
    }
    Ok(())
}

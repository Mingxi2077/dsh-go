use dsh_types::HostJsonV1;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;
#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("already running")]
    AlreadyRunning,
    #[error(transparent)]
    Io(#[from] io::Error),
}
pub struct InstanceGuard {
    _file: File,
    root: PathBuf,
}
impl InstanceGuard {
    pub fn acquire_default() -> Result<Self, InstanceError> {
        Self::acquire(
            &std::env::home_dir()
                .ok_or_else(|| io::Error::other("no home directory"))?
                .join(".dsh-go/agents"),
        )
    }
    pub fn acquire(root: &Path) -> Result<Self, InstanceError> {
        let root = std::path::absolute(root)?;
        fs::create_dir_all(&root)?;
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            o.share_mode(3);
        }
        let f = o.open(root.join("host.lock"))?;
        lock(&f)?;
        Ok(Self { _file: f, root })
    }
    pub fn publish(&self, host: &HostJsonV1) -> io::Result<()> {
        if host.v != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "host version"));
        }
        let mut f = NamedTempFile::new_in(&self.root)?;
        #[cfg(windows)]
        private_acl(f.path())?;
        let buf = Zeroizing::new(serde_json::to_vec(host)?);
        f.write_all(&buf)?;
        f.as_file().sync_all()?;
        f.persist(self.root.join("host.json"))?;
        Ok(())
    }
}
#[cfg(unix)]
fn lock(f: &File) -> Result<(), InstanceError> {
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::WouldBlock {
            return Err(InstanceError::AlreadyRunning);
        }
        return Err(e.into());
    }
    Ok(())
}
#[cfg(windows)]
fn lock(f: &File) -> Result<(), InstanceError> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{Foundation::*, Storage::FileSystem::*};
    match unsafe {
        LockFileEx(
            HANDLE(f.as_raw_handle()),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            None,
            1,
            0,
            &mut Default::default(),
        )
    } {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_LOCK_VIOLATION.to_hresult() => {
            Err(InstanceError::AlreadyRunning)
        }
        Err(e) => Err(io::Error::from(e).into()),
    }
}
#[cfg(windows)]
pub fn private_acl(path: &Path) -> io::Result<()> {
    use std::os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows::{
        Win32::{
            Foundation::*,
            Security::{Authorization::*, *},
            Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_READ, WRITE_DAC},
            System::Threading::*,
        },
        core::PWSTR,
    };
    let file = OpenOptions::new()
        .access_mode(WRITE_DAC.0 | FILE_GENERIC_READ.0)
        .open(path)?;
    unsafe {
        let mut raw = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)?;
        let _token = OwnedHandle::from_raw_handle(raw.0);
        let mut len = 0;
        let _ = GetTokenInformation(raw, TokenUser, None, 0, &mut len);
        let mut buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(raw, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len)?;
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: PWSTR(user.User.Sid.0.cast()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut acl = std::ptr::null_mut();
        SetEntriesInAclW(Some(&[entry]), None, &mut acl).ok()?;
        let result = SetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl),
            None,
        )
        .ok();
        LocalFree(Some(HLOCAL(acl.cast())));
        result.map_err(|e| io::Error::other(format!("SetSecurityInfo: {e}")))
    }
}

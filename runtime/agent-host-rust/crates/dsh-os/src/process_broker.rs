use std::{
    collections::HashMap,
    io,
    process::Command,
    sync::{Arc, Mutex, Weak},
};

pub enum ExternalProcess {
    Owned(ManagedChild),
    Borrowed(ExternalEndpoint),
}
#[derive(Clone, Debug)]
pub struct ExternalEndpoint {
    pub pid: u32,
    pub url: Option<String>,
}
pub trait ProcessBroker {
    /// Native launch path. Use spawn_owned for commands with custom pipes or environment.
    fn spawn_program(
        &self,
        program: &std::path::Path,
        args: &[&std::ffi::OsStr],
        cwd: Option<&std::path::Path>,
    ) -> io::Result<ManagedChild> {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        match self.spawn_owned(&mut command)? {
            ExternalProcess::Owned(child) => Ok(child),
            ExternalProcess::Borrowed(_) => Err(io::Error::other(
                "broker returned borrowed process for owned launch",
            )),
        }
    }
    fn spawn_owned(&self, command: &mut Command) -> io::Result<ExternalProcess>;
    fn borrow(&self, pid: u32) -> io::Result<ExternalProcess> {
        Ok(ExternalProcess::Borrowed(ExternalEndpoint {
            pid,
            url: None,
        }))
    }
}
#[derive(Default)]
pub struct JobBroker;
impl ProcessBroker for JobBroker {
    #[cfg(windows)]
    fn spawn_program(
        &self,
        program: &std::path::Path,
        args: &[&std::ffi::OsStr],
        cwd: Option<&std::path::Path>,
    ) -> io::Result<ManagedChild> {
        self.spawn(program, args, cwd)
    }
    fn spawn_owned(&self, command: &mut Command) -> io::Result<ExternalProcess> {
        ManagedChild::from_command(command).map(ExternalProcess::Owned)
    }
}
#[derive(Default)]
pub struct CodexPool(Mutex<HashMap<String, Weak<ExternalProcess>>>);
pub type CodexLease = Arc<ExternalProcess>;
impl CodexPool {
    pub fn lease(
        &self,
        key: &str,
        start: impl FnOnce() -> io::Result<ExternalProcess>,
    ) -> io::Result<CodexLease> {
        let mut pool = self
            .0
            .lock()
            .map_err(|_| io::Error::other("pool poisoned"))?;
        if let Some(p) = pool.get(key).and_then(Weak::upgrade) {
            return Ok(p);
        }
        pool.retain(|_, p| p.strong_count() != 0);
        let p = Arc::new(start()?);
        pool.insert(key.into(), Arc::downgrade(&p));
        Ok(p)
    }
}
#[cfg(unix)]
pub struct ManagedChild {
    pub child: std::process::Child,
}
#[cfg(unix)]
impl ManagedChild {
    fn from_command(c: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        Ok(Self {
            child: c.process_group(0).spawn()?,
        })
    }
    pub fn id(&self) -> u32 {
        self.child.id()
    }
    pub fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
    pub fn terminate(&mut self) -> io::Result<()> {
        if unsafe { libc::kill(-(self.id() as i32), libc::SIGKILL) } < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(e);
            }
        }
        self.child.wait()?;
        Ok(())
    }
}
#[cfg(unix)]
impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
#[cfg(windows)]
pub use win::{JobBinding, ManagedChild, batch_command_line};
#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        ffi::{OsStr, OsString},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::{ChildExt, CommandExt, ExitStatusExt},
        },
        path::Path,
        process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus},
    };
    use windows::{
        Win32::{
            Foundation::*,
            System::{JobObjects::*, Threading::*},
        },
        core::{PCWSTR, PWSTR},
    };
    fn handle(h: &impl AsRawHandle) -> HANDLE {
        HANDLE(h.as_raw_handle())
    }
    fn job(name: PCWSTR) -> io::Result<OwnedHandle> {
        unsafe {
            let raw = CreateJobObjectW(None, name)?;
            let owned = OwnedHandle::from_raw_handle(raw.0);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            Ok(owned)
        }
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum JobBinding {
        AtCreation,
        Suspended,
    }
    pub struct ManagedChild {
        pub binding: JobBinding,
        job: OwnedHandle,
        process: OwnedHandle,
        pid: u32,
        pub stdin: Option<ChildStdin>,
        pub stdout: Option<ChildStdout>,
        pub stderr: Option<ChildStderr>,
    }
    fn bind_suspended(job: HANDLE, process: HANDLE, thread: HANDLE) -> io::Result<()> {
        unsafe {
            let result = AssignProcessToJobObject(job, process).and_then(|_| {
                if ResumeThread(thread) == u32::MAX {
                    Err(windows::core::Error::from_thread())
                } else {
                    Ok(())
                }
            });
            if let Err(e) = result {
                TerminateProcess(process, 1)?;
                WaitForSingleObject(process, INFINITE);
                return Err(e.into());
            }
            Ok(())
        }
    }
    impl ManagedChild {
        // Preserve caller-supplied pipes, environment and platform options. Stable std
        // doesn't expose these for passing through a custom STARTUPINFOEX.
        pub(super) fn from_command(c: &mut Command) -> io::Result<Self> {
            Self::spawn_in_job(c, job(PCWSTR::null())?)
        }
        pub fn spawn_named(c: &mut Command, name: &str) -> io::Result<Self> {
            let name = windows::core::HSTRING::from(name);
            Self::spawn_in_job(c, job(PCWSTR(name.as_ptr()))?)
        }
        // Reopen the still-live job, never adopt a process solely by a recycled PID.
        pub fn adopt(name: &str, pid: u32) -> io::Result<Option<Self>> {
            use windows::Win32::System::SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE};
            let name = windows::core::HSTRING::from(name);
            unsafe {
                let raw =
                    match OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, false, &name) {
                        Ok(h) => h,
                        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
                        Err(e) => return Err(e.into()),
                    };
                let job = OwnedHandle::from_raw_handle(raw.0);
                let process = OwnedHandle::from_raw_handle(
                    OpenProcess(
                        PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        pid,
                    )?
                    .0,
                );
                let mut member = windows::core::BOOL::default();
                IsProcessInJob(handle(&process), Some(raw), &mut member)?;
                Ok(member.as_bool().then_some(Self {
                    binding: JobBinding::Suspended,
                    job,
                    process,
                    pid,
                    stdin: None,
                    stdout: None,
                    stderr: None,
                }))
            }
        }
        fn spawn_in_job(c: &mut Command, job: OwnedHandle) -> io::Result<Self> {
            let mut child = c
                .creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0)
                .spawn()?;
            bind_suspended(
                handle(&job),
                handle(&child),
                handle(&child.main_thread_handle()),
            )?;
            Ok(Self {
                job,
                binding: JobBinding::Suspended,
                pid: child.id(),
                stdin: child.stdin.take(),
                stdout: child.stdout.take(),
                stderr: child.stderr.take(),
                process: child.into(),
            })
        }
        pub fn id(&self) -> u32 {
            self.pid
        }
        pub fn process_ids(&self) -> io::Result<Vec<u32>> {
            let count = self.active_processes()? as usize;
            let mut storage = vec![
                0usize;
                count
                    + size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                        .div_ceil(size_of::<usize>())
            ];
            unsafe {
                QueryInformationJobObject(
                    Some(handle(&self.job)),
                    JobObjectBasicProcessIdList,
                    storage.as_mut_ptr().cast(),
                    (storage.len() * size_of::<usize>())
                        .try_into()
                        .map_err(io::Error::other)?,
                    None,
                )?;
                let list = storage.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
                let ids = std::slice::from_raw_parts(
                    (&raw const (*list).ProcessIdList).cast::<usize>(),
                    (*list).NumberOfProcessIdsInList as usize,
                );
                Ok(ids.iter().map(|&id| id as u32).collect())
            }
        }
        pub fn active_processes(&self) -> io::Result<u32> {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            unsafe {
                QueryInformationJobObject(
                    Some(handle(&self.job)),
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    None,
                )?;
            }
            Ok(info.ActiveProcesses)
        }
        pub fn terminate(&mut self) -> io::Result<()> {
            unsafe {
                TerminateJobObject(handle(&self.job), 1)?;
            }
            Ok(())
        }
        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.status(0)
        }
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            self.stdin.take();
            self.status(INFINITE)?
                .ok_or_else(|| io::Error::other("unexpected timeout"))
        }
        fn status(&self, timeout: u32) -> io::Result<Option<ExitStatus>> {
            let p = handle(&self.process);
            unsafe {
                match WaitForSingleObject(p, timeout) {
                    WAIT_OBJECT_0 => {
                        let mut code = 0;
                        GetExitCodeProcess(p, &mut code)?;
                        Ok(Some(ExitStatus::from_raw(code)))
                    }
                    WAIT_TIMEOUT => Ok(None),
                    _ => Err(io::Error::last_os_error()),
                }
            }
        }
    }
    fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
        let v: Vec<_> = s.encode_wide().collect();
        if v.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
        }
        Ok(v)
    }
    fn quoted(buf: &mut Vec<u16>, arg: &OsStr, batch: bool) -> io::Result<()> {
        let v = wide(arg)?;
        buf.push(34);
        if batch {
            if v.iter().any(|c| matches!(*c, 10 | 13 | 34 | 37)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported batch argument",
                ));
            }
            buf.extend(v);
        } else {
            let mut slashes = 0;
            for c in v {
                if c == 92 {
                    slashes += 1;
                    continue;
                }
                let count = if c == 34 { slashes * 2 + 1 } else { slashes };
                buf.extend(std::iter::repeat_n(92, count));
                buf.push(c);
                slashes = 0;
            }
            buf.extend(std::iter::repeat_n(92, slashes * 2));
        }
        buf.push(34);
        Ok(())
    }
    pub fn batch_command_line(program: &Path, args: &[impl AsRef<OsStr>]) -> io::Result<OsString> {
        let mut line = vec![34];
        quoted(&mut line, program.as_os_str(), true)?;
        for arg in args {
            line.push(32);
            quoted(&mut line, arg.as_ref(), true)?;
        }
        line.push(34);
        Ok(OsString::from_wide(&line))
    }
    struct Attributes {
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
        _storage: Vec<usize>,
    }
    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.ptr) }
        }
    }
    impl Attributes {
        fn new(job: &HANDLE) -> windows::core::Result<Self> {
            unsafe {
                let mut bytes = 0;
                let _ = InitializeProcThreadAttributeList(None, 1, None, &mut bytes);
                if bytes == 0 {
                    return Err(windows::core::Error::from_thread());
                }
                let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
                let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
                InitializeProcThreadAttributeList(Some(ptr), 1, None, &mut bytes)?;
                let list = Self {
                    ptr,
                    _storage: storage,
                };
                UpdateProcThreadAttribute(
                    ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                    Some(std::ptr::from_ref(job).cast()),
                    size_of::<HANDLE>(),
                    None,
                    None,
                )?;
                Ok(list)
            }
        }
    }
    fn unsupported(e: &windows::core::Error) -> bool {
        [ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER]
            .iter()
            .any(|c| c.to_hresult() == e.code())
    }
    impl JobBroker {
        pub fn spawn(
            &self,
            program: &Path,
            args: &[impl AsRef<OsStr>],
            cwd: Option<&Path>,
        ) -> io::Result<ManagedChild> {
            let batch = program.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
            });
            let mut line = Vec::new();
            if batch {
                line.extend("cmd.exe /d /v:off /s /c ".encode_utf16());
                line.extend(wide(&batch_command_line(program, args)?)?);
            } else {
                quoted(&mut line, program.as_os_str(), false)?;
                for a in args {
                    line.push(32);
                    quoted(&mut line, a.as_ref(), false)?;
                }
            }
            line.push(0);
            let directory = cwd.map(|p| wide(p.as_os_str())).transpose()?.map(|mut v| {
                v.push(0);
                v
            });
            let dir = directory
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
            let job = job(PCWSTR::null())?;
            let raw = handle(&job);
            let launch =
                |attrs: Option<&Attributes>| -> windows::core::Result<PROCESS_INFORMATION> {
                    let mut si = STARTUPINFOEXW::default();
                    let flags = if let Some(a) = attrs {
                        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
                        si.lpAttributeList = a.ptr;
                        EXTENDED_STARTUPINFO_PRESENT
                    } else {
                        si.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
                        CREATE_SUSPENDED
                    };
                    let mut info = PROCESS_INFORMATION::default();
                    let mut cmd = line.clone();
                    unsafe {
                        CreateProcessW(
                            None,
                            Some(PWSTR(cmd.as_mut_ptr())),
                            None,
                            None,
                            false,
                            flags | CREATE_NO_WINDOW,
                            None,
                            dir,
                            &si.StartupInfo,
                            &mut info,
                        )?;
                    }
                    Ok(info)
                };
            let (info, suspended) = match Attributes::new(&raw).and_then(|a| launch(Some(&a))) {
                Ok(pi) => (pi, false),
                Err(e) if unsupported(&e) => (launch(None)?, true),
                Err(e) => return Err(e.into()),
            };
            let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess.0) };
            let _thread = unsafe { OwnedHandle::from_raw_handle(info.hThread.0) };
            if suspended {
                bind_suspended(raw, info.hProcess, info.hThread)?;
            }
            Ok(ManagedChild {
                job,
                process,
                binding: if suspended {
                    JobBinding::Suspended
                } else {
                    JobBinding::AtCreation
                },
                pid: info.dwProcessId,
                stdin: None,
                stdout: None,
                stderr: None,
            })
        }
    }
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::{Foundation::*, System::Threading::*};
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                alive
            }
            Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    pid > 0
        && pid <= i32::MAX as u32
        && (unsafe { libc::kill(pid as i32, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

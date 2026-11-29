// 来源：feat/hall 62e8bdb4c src-tauri/src/hall/tasks/runtime/exit/windows.rs (Windows: not compiled or run on this Mac)
//! Owned Job Object; no breakaway, kill-on-close. User code is suspended until
//! assignment succeeds. Every failure terminates and waits for our exact child.
use std::{
    io,
    mem::{size_of, zeroed},
};
use onehall_core::tasks::runtime::RunDomain;
use tokio::process::{Child, Command};
use std::os::windows::process::CommandExt as _;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            GetExitCodeProcess, GetProcessIdOfThread, OpenThread, ResumeThread, TerminateProcess,
            WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, INFINITE,
            THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};
struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
pub struct NativeGroup {
    job: Handle,
    spawned: std::sync::atomic::AtomicUsize,
    leaders: std::sync::Mutex<Vec<super::birth::Birth>>,
    record: std::sync::Mutex<Option<std::path::PathBuf>>,
}
impl NativeGroup {
    pub fn new() -> io::Result<Self> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let group = Self { job: Handle(job), spawned: Default::default(), leaders: Default::default(), record: Default::default() };
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(group)
    }
    pub fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        command
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let result = self.assign_and_resume(&child);
        if let Err(error) = result {
            if let Some(handle) = child.raw_handle() {
                // A still-suspended owned process must not be abandoned. No PID lookup.
                unsafe {
                    TerminateProcess(handle.cast(), 1);
                    WaitForSingleObject(handle.cast(), INFINITE);
                }
            }
            let _ = child.try_wait();
            return Err(error);
        }
        self.spawned.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(identity) = child.id().and_then(super::birth::birth) {
            self.leaders.lock().unwrap().push(identity);
            self.save_record();
        }
        Ok(child)
    }
    /// Keep the leaders of this run on disk at `path` from now on.
    pub fn record_to(&self, path: std::path::PathBuf) {
        *self.record.lock().unwrap() = Some(path);
    }
    fn save_record(&self) {
        if let Some(path) = self.record.lock().unwrap().as_ref() {
            let leaders = self.leaders.lock().unwrap().clone();
            let _ = super::save_leaders(path, &leaders);
        }
    }
    fn assign_and_resume(&self, child: &Child) -> io::Result<()> {
        let handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("Missing owned child handle"))?;
        if unsafe { AssignProcessToJobObject(self.job.0, handle.cast()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("Missing owned child identity"))?;
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Handle(snapshot);
        let mut entry: THREADENTRY32 = unsafe { zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut next = unsafe { Thread32First(snapshot.0, &mut entry) };
        let mut thread = None;
        while next != 0 {
            if entry.th32OwnerProcessID == pid {
                if thread.is_some() {
                    return Err(io::Error::other("Unexpected threads before native launch"));
                }
                let raw = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                        0,
                        entry.th32ThreadID,
                    )
                };
                if raw.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let owned = Handle(raw);
                if unsafe { GetProcessIdOfThread(raw) } != pid {
                    return Err(io::Error::other("Child thread ownership changed"));
                }
                thread = Some(owned);
            }
            next = unsafe { Thread32Next(snapshot.0, &mut entry) };
        }
        let thread =
            thread.ok_or_else(|| io::Error::other("Suspended child thread unavailable"))?;
        let mut exit = 0;
        if unsafe { GetExitCodeProcess(handle.cast(), &mut exit) } == 0 || exit != 259 {
            return Err(io::Error::other("Child exited before assignment"));
        }
        if unsafe { ResumeThread(thread.0) } != 1 {
            return Err(io::Error::other(
                "Native child did not resume from creation suspension",
            ));
        }
        Ok(())
    }
    pub fn kill_all(&self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.job.0, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn populated(&self) -> io::Result<bool> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        if unsafe {
            QueryInformationJobObject(
                self.job.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses != 0)
    }
}


impl NativeGroup {
    pub fn any_alive(&self) -> bool {
        self.populated().unwrap_or(true)
    }
    pub fn leader_count(&self) -> usize {
        self.spawned.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub fn leaders_gone(&self) -> usize {
        if self.any_alive() { 0 } else { self.leader_count() }
    }
}
impl RunDomain for NativeGroup {
    fn cancel(&self) -> io::Result<()> {
        self.kill_all()
    }
    fn populated(&self) -> io::Result<bool> {
        NativeGroup::populated(self)
    }
}

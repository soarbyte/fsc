//! Windows command containment. Start suspended, assign a Job Object, then resume.
use anyhow::{Context, Result, ensure};
use std::{
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    },
};

pub struct Job(OwnedHandle);

impl Job {
    pub fn new() -> Result<Self> {
        // SAFETY: null attributes/name request a new unnamed, non-inheritable job.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        ensure!(
            !handle.is_null(),
            "cannot create command job: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: CreateJobObjectW returned a valid handle owned by this scope.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        // SAFETY: this C structure contains only integer and pointer fields; zero is valid.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: info has the exact size/type expected by this information class.
        let ok = unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        ensure!(
            ok != 0,
            "cannot configure command job: {}",
            std::io::Error::last_os_error()
        );
        Ok(job)
    }

    pub fn assign_and_resume(&self, child: &tokio::process::Child) -> Result<()> {
        let process = child.raw_handle().context("missing child process handle")?;
        // SAFETY: both handles remain owned and valid for this call.
        let assigned = unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) };
        ensure!(
            assigned != 0,
            "cannot assign command to job: {}",
            std::io::Error::last_os_error()
        );
        let pid = child.id().context("missing suspended process id")?;
        // SAFETY: the snapshot API has no caller-owned pointer parameters.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        ensure!(
            snapshot != INVALID_HANDLE_VALUE,
            "cannot inspect command threads"
        );
        // SAFETY: the successful snapshot handle is now owned by this scope.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        // SAFETY: THREADENTRY32 is a C structure with zero-valid integer fields.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: entry is initialized to the size required by Thread32First/Next.
        let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        let mut resumed = false;
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the ID came from the snapshot; request only resume rights.
                let thread: HANDLE =
                    unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                ensure!(!thread.is_null(), "cannot open command thread");
                // SAFETY: OpenThread returned a valid newly owned handle.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                // SAFETY: the thread belongs to our still-suspended, job-contained child.
                ensure!(
                    unsafe { ResumeThread(thread.as_raw_handle()) } != u32::MAX,
                    "cannot resume command thread"
                );
                resumed = true;
            }
            // SAFETY: the snapshot and entry remain valid throughout enumeration.
            found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        ensure!(resumed, "suspended command thread not found");
        Ok(())
    }
}

//! The windows helper's job object (m67 §5.1): the helper (and only the helper: whatever it
//! starts, such as an app `sys.open` opens, breaks away silently) is ended when the host exits,
//! however it exits. Nested jobs are fine on Windows 8 and later (the host itself may be in one).

use std::ffi::c_void;
use std::os::windows::io::RawHandle;
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
};

/// The job handle as an integer (a HANDLE is not Send). Never closed: the system closes it when
/// the host exits, and that ends the helper.
static JOB: OnceLock<Result<usize, String>> = OnceLock::new();

fn create() -> Result<usize, String> {
    let basic = JOBOBJECT_BASIC_LIMIT_INFORMATION {
        LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        ..Default::default()
    };
    let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: basic,
        ..Default::default()
    };
    let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
    let size = u32::try_from(size).map_err(|e| e.to_string())?;
    let info_ptr: *const c_void = std::ptr::addr_of!(info).cast();
    // SAFETY: plain Win32 calls; `info` outlives the call and `size` is its size.
    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null());
        let job = job.map_err(|e| e.to_string())?;
        let class = JobObjectExtendedLimitInformation;
        let set = SetInformationJobObject(job, class, info_ptr, size);
        set.map_err(|e| e.to_string())?;
        Ok(job.0 as usize)
    }
}

/// Puts a helper process in the door's job.
pub(crate) fn assign(process: RawHandle) -> Result<(), String> {
    let job = JOB.get_or_init(create).clone()?;
    let job = HANDLE(job as *mut c_void);
    let process = HANDLE(process);
    // SAFETY: both handles are valid: the job is never closed and the child is alive (the
    // caller holds its handle).
    let assigned = unsafe { AssignProcessToJobObject(job, process) };
    assigned.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_is_created_once() {
        let first = JOB.get_or_init(create).clone();
        assert!(first.is_ok(), "{first:?}");
        assert_eq!(JOB.get_or_init(create).clone(), first);
    }
}

//! Job Object 守卫：每次执行新建一个 Job，句柄不可继承；任何异常路径析构时都终止整个 Job。

use std::ffi::c_void;
use std::mem::{size_of_val, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};

pub struct JobGuard {
    h: OwnedHandle,
    released: bool,
}

impl JobGuard {
    /// `name` 只在测试专用的命名 Job 时传入（`Local\...`）；正式路径是匿名 Job。
    pub fn new(name: Option<&str>) -> std::io::Result<Self> {
        let wname: Option<Vec<u16>> = name.map(|n| n.encode_utf16().chain([0]).collect());
        // SECURITY_ATTRIBUTES 为空 → 句柄不可继承
        let h = unsafe { CreateJobObjectW(null(), wname.as_ref().map_or(null(), |w| w.as_ptr())) };
        if h.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = JobGuard { h: unsafe { OwnedHandle::from_raw_handle(h) }, released: false };
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        // 允许显式脱离（有意后台化的守护进程），不设静默脱离
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        job.set_limits(&info)?;
        Ok(job)
    }

    pub fn raw(&self) -> HANDLE {
        self.h.as_raw_handle()
    }

    fn set_limits(&self, info: &JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> std::io::Result<()> {
        let ok = unsafe {
            SetInformationJobObject(
                self.raw(),
                JobObjectExtendedLimitInformation,
                info as *const _ as *const c_void,
                size_of_val(info) as u32,
            )
        };
        if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    }

    /// 终止 Job 内的全部进程。
    pub fn terminate(&self) {
        unsafe { TerminateJobObject(self.raw(), 1) };
    }

    /// 干净结束：先查询、再清除 KILL_ON_JOB_CLOSE 后写回（保留其余字段），然后关闭句柄，
    /// 残留的守护进程照常保留。任何一步失败都退回终止整个 Job 并返回 `false`。
    pub fn release_clean(mut self) -> bool {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let mut ret = 0u32;
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw(),
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut c_void,
                size_of_val(&info) as u32,
                &mut ret,
            )
        };
        if ok == 0 {
            return false; // Drop 终止 Job
        }
        info.BasicLimitInformation.LimitFlags &= !JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if self.set_limits(&info).is_ok() {
            self.released = true;
            true
        } else {
            false
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.released {
            self.terminate();
        }
        // OwnedHandle 随后 CloseHandle
    }
}

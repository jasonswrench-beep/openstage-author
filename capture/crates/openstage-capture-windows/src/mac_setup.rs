// SPDX-License-Identifier: Apache-2.0
//! What the first-run check asks a Mac: whether the author has let this program use the microphone and the
//! camera (System Settings, Privacy and Security), and how much room the disk has.

use crate::setup::{Access, SystemFacts};
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo};
use std::ffi::CString;
use std::path::Path;

pub struct MacFacts;

fn access(media: Option<&AVMediaType>, setting: &str) -> Access {
    let Some(media) = media else { return Access::Unknown };
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media) };
    if status == AVAuthorizationStatus::Authorized {
        Access::Allowed
    } else if status == AVAuthorizationStatus::Denied {
        Access::Blocked(format!(
            "The Mac has not allowed OpenStage Recorder to use the {setting}. Open System Settings, choose Privacy and Security, then {}, and turn on OpenStage Recorder.",
            if setting == "camera" { "Camera" } else { "Microphone" }
        ))
    } else if status == AVAuthorizationStatus::Restricted {
        Access::Blocked(format!(
            "This Mac does not allow the {setting} to be used (a setting made by whoever manages the Mac). Ask them to allow it."
        ))
    } else {
        // Not asked yet: the Mac asks the author the first time a recording uses it.
        Access::Unknown
    }
}

impl SystemFacts for MacFacts {
    fn microphone_access(&self) -> Access {
        access(unsafe { AVMediaTypeAudio }, "microphone")
    }

    fn camera_access(&self) -> Access {
        access(unsafe { AVMediaTypeVideo }, "camera")
    }

    fn free_disk_bytes(&self, dir: &Path) -> Option<u64> {
        // Ask about the folder if it exists, otherwise the nearest folder above it that does.
        let mut folder = dir.to_path_buf();
        if folder.as_os_str().is_empty() {
            folder = std::env::current_dir().ok()?;
        }
        while !folder.exists() {
            if !folder.pop() {
                return None;
            }
        }
        let path = CString::new(folder.as_os_str().as_encoded_bytes()).ok()?;
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
            return None;
        }
        Some(stats.f_bavail as u64 * stats.f_frsize as u64)
    }
}

/// Whether a process with this number is running. When that cannot be told, it is taken as running.
pub(crate) fn process_running(process: u32) -> bool {
    let Ok(pid) = i32::try_from(process) else { return true };
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM: it exists but belongs to someone else. ESRCH: there is no such process.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

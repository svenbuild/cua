// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Enumerate running processes on Windows.
//!
//! Uses CreateToolhelp32Snapshot / Process32FirstW / Process32NextW (simpler
//! and more portable than NtQuerySystemInformation or EnumProcesses+psapi).

use std::collections::HashMap;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

pub use crate::process_selection::ProcessInfo;
use crate::process_selection::{descendants_from_processes, related_processes_from_processes};

/// Return all running processes (pid, parent_pid, executable name).
pub fn list_processes() -> Vec<ProcessInfo> {
    let mut result = Vec::new();
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(_) => return result,
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name = decode_wstr(&entry.szExeFile);
                result.push(ProcessInfo {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    name,
                });
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    result
}

/// Executable names of the processes `pids`, as [`list_processes`] gives them.
/// A pid with no process has no entry.
///
/// Windows answers for one process in microseconds. The whole table takes tens
/// of milliseconds with a few hundred processes, so it is read only for a pid
/// that Windows gives no image path for, such as a system process.
pub fn process_names(pids: impl IntoIterator<Item = u32>) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    let mut table = None;
    for pid in pids {
        let name = image_name(pid).or_else(|| {
            table
                .get_or_insert_with(list_processes)
                .iter()
                .find(|process| process.pid == pid)
                .map(|process| process.name.clone())
        });
        names.extend(name.map(|name| (pid, name)));
    }
    names
}

/// The file name of the image `pid` was started from. The kernel keeps that
/// path from the start of the process and gives it to any user, for processes
/// of others too, so this needs no process handle.
fn image_name(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS,
    };
    use windows::Win32::Foundation::UNICODE_STRING;

    /// `SystemProcessIdInformation` and its argument.
    const PROCESS_ID_INFORMATION: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(88);
    #[repr(C)]
    struct ProcessIdInformation {
        process_id: usize,
        image_name: UNICODE_STRING,
    }

    let mut path = [0u16; 1024];
    let mut information = ProcessIdInformation {
        process_id: pid as usize,
        image_name: UNICODE_STRING {
            Length: 0,
            MaximumLength: std::mem::size_of_val(&path) as u16,
            Buffer: PWSTR(path.as_mut_ptr()),
        },
    };
    // SAFETY: the kernel reads the pid and writes at most `MaximumLength`
    // bytes to `path`, then the used length. Both outlive the call.
    let status = unsafe {
        NtQuerySystemInformation(
            PROCESS_ID_INFORMATION,
            std::ptr::from_mut(&mut information).cast(),
            std::mem::size_of::<ProcessIdInformation>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status.is_err() {
        return None;
    }
    let path = path.get(..usize::from(information.image_name.Length) / 2)?;
    let path = String::from_utf16_lossy(path);
    let (_, name) = path.rsplit_once('\\')?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// Package identity Windows attests for a running process. Both fields are
/// `None` for an unpackaged (classic Win32) process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageIdentity {
    /// Package family name, e.g. `Microsoft.WindowsNotepad_8wekyb3d8bbwe`.
    pub family_name: Option<String>,
    /// Application User Model ID, `{PackageFamilyName}!{AppId}`. `None` for a
    /// packaged process that was not activated as an application.
    pub app_user_model_id: Option<String>,
}

/// Read the package identity of `pid` from its process token. Unlike the
/// executable name, this cannot be claimed by an unpackaged process.
pub fn process_package_identity(pid: u32) -> PackageIdentity {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Storage::Packaging::Appx::{
        GetApplicationUserModelId, GetPackageFamilyName,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return PackageIdentity::default();
        };
        // PACKAGE_FAMILY_NAME_MAX_LENGTH is 64 and
        // APPLICATION_USER_MODEL_ID_MAX_LENGTH is 130 (plus the terminator).
        let mut family = [0_u16; 128];
        let mut family_len = family.len() as u32;
        let family_name =
            (GetPackageFamilyName(process, &mut family_len, Some(PWSTR(family.as_mut_ptr())))
                == ERROR_SUCCESS)
                .then(|| decode_wstr(&family))
                .filter(|value| !value.is_empty());
        let mut aumid = [0_u16; 256];
        let mut aumid_len = aumid.len() as u32;
        let app_user_model_id =
            (GetApplicationUserModelId(process, &mut aumid_len, Some(PWSTR(aumid.as_mut_ptr())))
                == ERROR_SUCCESS)
                .then(|| decode_wstr(&aumid))
                .filter(|value| !value.is_empty());
        let _ = CloseHandle(process);
        PackageIdentity {
            family_name,
            app_user_model_id,
        }
    }
}

fn decode_wstr(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Return all transitive descendants of `root_pid` (BFS through the process
/// tree). Includes processes that may have been spawned *after* `root_pid`
/// itself exited — useful for tracking launcher-stub chains where the
/// originally-launched binary re-execs into another process and exits (GIMP's
/// `gimp-3.exe` → `gimp-3.2.exe`; LibreOffice's `swriter.exe` → `soffice.bin`).
///
/// The result is in arrival order, which on Windows tends to correlate with
/// process-creation order — useful when picking the "main" descendant to
/// query for windows. Always includes `root_pid` itself first (even if it's
/// no longer alive, callers handle the empty-windows case the same way).
pub fn list_descendants(root_pid: u32) -> Vec<u32> {
    let all = list_processes();
    descendants_from_processes(root_pid, &all)
}

/// Return the launch receipt root and its transitive descendants, root first.
/// Executable-name similarity does not establish launch ancestry.
pub fn related_processes(root_pid: u32, _exe_basename: &str) -> Vec<u32> {
    related_processes_from_processes(root_pid, _exe_basename, &list_processes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every process Windows names an image for must get the name the process
    /// table gives. A process can end between the two reads, never change.
    #[test]
    fn a_single_name_is_the_one_in_the_process_table() {
        let processes = list_processes();
        let mut named = 0;
        for process in &processes {
            if let Some(name) = image_name(process.pid) {
                assert_eq!(name, process.name, "pid {}", process.pid);
                named += 1;
            }
        }
        assert!(
            named * 10 > processes.len() * 9,
            "{named} of {}",
            processes.len()
        );

        let own = std::process::id();
        let names = process_names([0, 4, own, u32::MAX]);
        let expected: HashMap<u32, String> = processes
            .into_iter()
            .filter(|process| [0, 4, own].contains(&process.pid))
            .map(|process| (process.pid, process.name))
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn unpackaged_test_process_has_no_package_identity() {
        assert_eq!(
            process_package_identity(std::process::id()),
            PackageIdentity::default()
        );
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Same-architecture process command-line evidence without a helper process.
//!
//! Windows has no plaintext command line in Toolhelp. WMI can answer it, but
//! spawning PowerShell for every browser bind leaves browser tools dependent
//! on an unbounded external service. The driver instead uses the documented
//! process-open/memory-read primitives together with the same-architecture
//! PEB layout exposed by the Windows crate. A Wow64 target is refused rather
//! than misread.

use std::ffi::c_void;

use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows::core::BOOL;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Threading::{
    IsWow64Process, OpenProcess, PEB, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ, RTL_USER_PROCESS_PARAMETERS,
};

const MAX_COMMAND_LINE_BYTES: usize = 64 * 1024;

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn read_memory(handle: HANDLE, address: *const c_void, bytes: &mut [u8]) -> Result<(), String> {
    unsafe {
        ReadProcessMemory(
            handle,
            address,
            bytes.as_mut_ptr().cast::<c_void>(),
            bytes.len(),
            None,
        )
    }
    .map_err(|error| format!("ReadProcessMemory at {address:p} failed: {error}"))
}

fn read_struct<T: Default>(handle: HANDLE, address: *const c_void) -> Result<T, String> {
    let mut value = T::default();
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut value as *mut T).cast::<u8>(),
            size_of::<T>(),
        )
    };
    read_memory(handle, address, bytes)?;
    Ok(value)
}

/// Read one live same-architecture process's command line directly from its
/// process parameters. This is observation-only evidence; it neither injects
/// nor writes into the target process.
pub(crate) fn native_process_command_line(pid: u32) -> Result<String, String> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ;
    let handle = unsafe { OpenProcess(access, false, pid) }
        .map_err(|error| format!("could not open process {pid}: {error}"))?;
    let handle = HandleGuard(handle);

    let mut wow64 = BOOL(0);
    unsafe { IsWow64Process(handle.0, &mut wow64) }
        .map_err(|error| format!("could not determine the architecture of process {pid}: {error}"))?;
    if wow64.as_bool() {
        return Err(format!(
            "process {pid} is a Wow64 process; cross-bitness command-line evidence is unsupported"
        ));
    }

    let mut basic = PROCESS_BASIC_INFORMATION::default();
    let mut returned = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessBasicInformation,
            (&mut basic as *mut PROCESS_BASIC_INFORMATION).cast::<c_void>(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut returned,
        )
    };
    if status.0 != 0 || basic.PebBaseAddress.is_null() {
        return Err(format!(
            "NtQueryInformationProcess for process {pid} failed: 0x{:08x}",
            status.0
        ));
    }

    let peb: PEB = read_struct(handle.0, basic.PebBaseAddress.cast::<c_void>())?;
    if peb.ProcessParameters.is_null() {
        return Err(format!("process {pid} has no process-parameters pointer"));
    }
    let parameters: RTL_USER_PROCESS_PARAMETERS =
        read_struct(handle.0, peb.ProcessParameters.cast::<c_void>())?;
    let length = usize::from(parameters.CommandLine.Length);
    if length == 0 || parameters.CommandLine.Buffer.is_null() {
        return Err(format!("process {pid} has an empty command line"));
    }
    if length > MAX_COMMAND_LINE_BYTES || length % 2 != 0 {
        return Err(format!(
            "process {pid} reported an invalid command-line length of {length} bytes"
        ));
    }

    let mut wide = vec![0u16; length / 2];
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(wide.as_mut_ptr().cast::<u8>(), length)
    };
    read_memory(
        handle.0,
        parameters.CommandLine.Buffer.0.cast::<c_void>(),
        bytes,
    )?;
    String::from_utf16(&wide)
        .map_err(|error| format!("process {pid} command line was not valid UTF-16: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_command_line_is_read_natively() {
        let command = native_process_command_line(std::process::id())
            .expect("the current test process must expose its own command line");
        assert!(
            command.contains("platform_windows"),
            "unexpected test process command line: {command:?}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn child_process_command_line_is_read_natively() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/c", "ping 127.0.0.1 -n 30 >nul"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the command-line fixture");
        let result = native_process_command_line(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let command = result.expect("the live child process must expose its command line");
        assert!(
            command.contains("ping") && command.contains("127.0.0.1") && command.contains("-n 30"),
            "unexpected child process command line: {command:?}"
        );
    }
}

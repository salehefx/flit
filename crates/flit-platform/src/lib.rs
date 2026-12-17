//! Windows-specific platform helpers: sleep/shutdown requests and per-user startup registration.

use std::path::Path;
use std::process::Command;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("platform action failed: {0}")]
    Failed(String),
    #[error("this action is not supported on this platform")]
    Unsupported,
}

/// Power actions are behind a trait so the scheduler's decision logic can be tested without ever
/// suspending or shutting down the developer's machine.
pub trait PowerControl: Send + Sync {
    fn sleep(&self) -> Result<(), PlatformError>;
    fn shutdown(&self) -> Result<(), PlatformError>;
}

#[derive(Debug, Default)]
pub struct WindowsPower;

impl PowerControl for WindowsPower {
    fn sleep(&self) -> Result<(), PlatformError> {
        imp::sleep()
    }

    fn shutdown(&self) -> Result<(), PlatformError> {
        imp::shutdown()
    }
}

#[cfg(windows)]
mod imp {
    use super::PlatformError;

    pub fn sleep() -> Result<(), PlatformError> {
        // SetSuspendState(Hibernate=false, ForceCritical=false, DisableWakeEvents=false)
        let ok = unsafe { windows_sys::Win32::System::Power::SetSuspendState(0, 0, 0) };
        if ok != 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            Err(PlatformError::Failed(format!(
                "Windows refused the sleep request: {err}"
            )))
        }
    }

    pub fn shutdown() -> Result<(), PlatformError> {
        // Ask Windows for a normal, planned shutdown. Applications get a chance to close; Flit does
        // not force-kill other programs. Works for the current interactive user.
        let output = std::process::Command::new("shutdown")
            .args([
                "/s",
                "/t",
                "0",
                "/d",
                "p:0:0",
                "/c",
                "Flit scheduled shutdown",
            ])
            .output()
            .map_err(|e| PlatformError::Failed(format!("could not run shutdown: {e}")))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(PlatformError::Failed(format!(
                "Windows refused the shutdown request{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )))
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::PlatformError;

    pub fn sleep() -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    pub fn shutdown() -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Flit";

/// Enable or disable Flit launching minimized to the tray when the current user signs in.
pub fn set_start_with_windows(enabled: bool, exe_path: &Path) -> Result<(), PlatformError> {
    if enabled {
        let exe = exe_path.to_string_lossy();
        // The registry value is a command line; quote the executable path.
        let value = format!("\"{exe}\" --tray");
        let status = Command::new("reg")
            .args([
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f",
            ])
            .output()
            .map_err(|e| PlatformError::Failed(format!("could not run reg.exe: {e}")))?;
        if status.status.success() {
            Ok(())
        } else {
            Err(PlatformError::Failed(
                String::from_utf8_lossy(&status.stderr).trim().to_string(),
            ))
        }
    } else {
        // Deleting a value that doesn't exist is fine; treat any failure as non-fatal unless it's a
        // real error. `reg delete /f` returns nonzero when the value is already absent.
        let status = Command::new("reg")
            .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
            .output()
            .map_err(|e| PlatformError::Failed(format!("could not run reg.exe: {e}")))?;
        if status.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&status.stderr).to_ascii_lowercase();
            if stderr.contains("unable to find") || stderr.contains("not found") {
                Ok(())
            } else {
                Err(PlatformError::Failed(
                    String::from_utf8_lossy(&status.stderr).trim().to_string(),
                ))
            }
        }
    }
}

pub fn is_start_with_windows_enabled() -> bool {
    Command::new("reg")
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Cross-process guard that ensures only one Flit instance owns the per-session single-instance
/// mutex. Dropping the guard releases it.
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// Try to become the primary Flit instance for this Windows session. Returns `None` if another
/// process already holds the mutex (or the mutex could not be created).
#[cfg(windows)]
pub fn try_acquire_single_instance() -> Option<SingleInstanceGuard> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\Flit-SingleInstance"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstanceGuard { handle })
}

#[cfg(not(windows))]
pub fn try_acquire_single_instance() -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard {})
}

/// Show a native error message box without adding a TaskDialog/comctl32-v6 import to `flit.exe`
/// (which would break the headless installer helper modes on systems without that manifest).
pub fn show_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let title_w: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let message_w: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        eprintln!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake power controller proving the trait is object-safe and usable in scheduler wiring.
    struct FakePower;
    impl PowerControl for FakePower {
        fn sleep(&self) -> Result<(), PlatformError> {
            Ok(())
        }
        fn shutdown(&self) -> Result<(), PlatformError> {
            Ok(())
        }
    }

    #[test]
    fn power_control_is_object_safe() {
        let power: Box<dyn PowerControl> = Box::new(FakePower);
        assert!(power.sleep().is_ok());
        assert!(power.shutdown().is_ok());
    }
}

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

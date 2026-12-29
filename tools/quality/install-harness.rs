//! Standalone process for the isolated Windows installation checks.

#[cfg(windows)]
#[path = "verify-user-install-windows.rs"]
mod windows;

/// Only the Windows executable redirects registry handles in its own process.
fn main() {
    #[cfg(windows)]
    windows::run();
    #[cfg(not(windows))]
    {
        eprintln!("The registry integration check requires Windows.");
        std::process::exit(1);
    }
}

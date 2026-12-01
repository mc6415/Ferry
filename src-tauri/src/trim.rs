//! Manual TRIM: tells an SSD which space is free, so it can clean up in its own time.
//!
//! Windows only for now. Ferry itself never runs as admin: only Windows' own `defrag.exe` does,
//! after Windows asks for permission.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Outcome {
    Done,
    /// The permission prompt was declined.
    Declined,
}

/// The drive a library is on (e.g. `C:`) if Ferry can TRIM it: a local drive with its own
/// letter, which says it supports TRIM.
pub fn trimmable_drive(library: &str) -> Option<String> {
    imp::trimmable_drive(library)
}

/// TRIMs a drive from [`trimmable_drive`] and waits for it to finish. `window` is the handle of
/// the window to show the permission prompt for, or 0.
pub fn run(drive: &str, window: isize) -> Result<Outcome, String> {
    imp::run(drive, window)
}

/// `C:` from a volume's root (`C:\`). Anything else, like a volume mounted in a folder, gives
/// `None`. The result goes on an admin command line, so it's only ever a letter and a colon.
#[cfg(any(windows, test))]
fn drive_from_root(root: &str) -> Option<String> {
    match root.as_bytes() {
        [letter, b':', b'\\'] if letter.is_ascii_alphabetic() => {
            Some(format!("{}:", letter.to_ascii_uppercase() as char))
        }
        _ => None,
    }
}

#[cfg(windows)]
mod imp {
    use super::{Outcome, drive_from_root};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, GetLastError, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY, StorageDeviceTrimProperty,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(buf.len())])
    }

    pub fn trimmable_drive(library: &str) -> Option<String> {
        let mut root = [0u16; 1024];
        // SAFETY: the path ends in a null, and the buffer's real length is passed.
        if unsafe { GetVolumePathNameW(wide(library).as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        let drive = drive_from_root(&from_wide(&root))?;
        // SAFETY: the path ends in a null.
        let fixed = unsafe { GetDriveTypeW(wide(&format!("{drive}\\")).as_ptr()) } == DRIVE_FIXED;
        (fixed && supports_trim(&drive)).then_some(drive)
    }

    /// Asks the drive whether it supports TRIM. Doesn't need admin.
    fn supports_trim(drive: &str) -> bool {
        let path = wide(&format!(r"\\.\{drive}"));
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceTrimProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        // A DEVICE_TRIM_DESCRIPTOR: version, size, then the TRIM flag in byte 8. Read as bytes
        // because Rust's `bool` in the real struct can't safely hold anything but 0 or 1.
        let mut out = [0u8; 12];
        let mut got = 0u32;
        // SAFETY: the pointers are to live values and their real sizes are passed. Opening with
        // no access rights only allows queries, and the handle is closed before returning.
        unsafe {
            let h = CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, null(), OPEN_EXISTING, 0, null_mut());
            if h == INVALID_HANDLE_VALUE {
                return false;
            }
            let ok = DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const query).cast(),
                size_of_val(&query) as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut got,
                null_mut(),
            );
            CloseHandle(h);
            ok != 0 && got >= 9 && out[8] != 0
        }
    }

    pub fn run(drive: &str, window: isize) -> Result<Outcome, String> {
        // Checked again here, as this is what ends up on the admin command line.
        let drive = drive_from_root(&format!("{drive}\\")).ok_or("Not a drive letter")?;
        // ShellExecuteEx wants COM set up in its own way, so give it a thread of its own.
        std::thread::spawn(move || run_elevated(&drive, window)).join().map_err(|_| "TRIM stopped unexpectedly".to_string())?
    }

    fn run_elevated(drive: &str, window: isize) -> Result<Outcome, String> {
        // The full path, so nothing else called defrag.exe can be run as admin instead.
        let mut dir = [0u16; 260];
        // SAFETY: the buffer's real length is passed.
        let len = unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
        if len == 0 || len >= dir.len() {
            return Err("Couldn't find the Windows system folder".into());
        }
        let exe = wide(&format!(r"{}\defrag.exe", from_wide(&dir)));
        let args = wide(&format!("{drive} /L")); // /L = TRIM
        let verb = wide("runas");

        // SAFETY: every string ends in a null and outlives the call. The process handle is only
        // used if Windows returned one, and is closed afterwards. COM is only uninitialised if
        // it was successfully initialised.
        unsafe {
            let com = CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
            info.hwnd = window as _;
            info.lpVerb = verb.as_ptr();
            info.lpFile = exe.as_ptr();
            info.lpParameters = args.as_ptr();
            info.nShow = SW_HIDE;
            let started = ShellExecuteExW(&mut info) != 0;
            let error = GetLastError();
            if com >= 0 {
                CoUninitialize();
            }
            if !started {
                return if error == ERROR_CANCELLED {
                    Ok(Outcome::Declined)
                } else {
                    Err(format!("Couldn't start TRIM: {}", std::io::Error::from_raw_os_error(error as i32)))
                };
            }
            if info.hProcess.is_null() {
                return Err("TRIM started, but Ferry couldn't follow its progress".into());
            }
            let mut code = u32::MAX;
            let waited = WaitForSingleObject(info.hProcess, INFINITE) == WAIT_OBJECT_0
                && GetExitCodeProcess(info.hProcess, &mut code) != 0;
            CloseHandle(info.hProcess);
            match (waited, code) {
                (true, 0) => Ok(Outcome::Done),
                (true, code) => Err(format!("Windows couldn't TRIM {drive} (error {code:#x})")),
                (false, _) => Err("Couldn't tell whether TRIM finished".into()),
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Outcome;

    pub fn trimmable_drive(_library: &str) -> Option<String> {
        None
    }

    pub fn run(_drive: &str, _window: isize) -> Result<Outcome, String> {
        Err("TRIM from Ferry is only available on Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_plain_drive_letters() {
        assert_eq!(drive_from_root("C:\\").as_deref(), Some("C:"));
        assert_eq!(drive_from_root("d:\\").as_deref(), Some("D:"));
        for bad in ["", "C:", "C:/", "C:\\Games\\", "\\\\PC\\Share\\", "1:\\", "é:\\", "C: /X\\", "\\\\?\\C:\\"] {
            assert_eq!(drive_from_root(bad), None, "{bad}");
        }
    }

    #[test]
    fn checking_for_trim_support_is_safe() {
        // Only a query. What it says depends on the PC, but it must never be a made-up drive.
        let dir = std::env::temp_dir();
        if let Some(d) = trimmable_drive(&dir.display().to_string()) {
            assert!(d.len() == 2 && d.ends_with(':'), "{d}");
        }
    }

    #[test]
    fn refuses_to_run_on_anything_but_a_drive_letter() {
        // Fails before anything is started.
        assert!(run("C: /X", 0).is_err());
        assert!(run("", 0).is_err());
    }
}

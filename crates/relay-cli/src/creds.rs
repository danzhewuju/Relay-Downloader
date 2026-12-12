//! Session-token storage.
//!
//! Windows uses the Credential Manager, macOS the Keychain and Linux the Secret
//! Service (via `secret-tool`). When no usable store exists we deliberately do
//! *not* fall back to a plaintext file: the caller keeps the token in memory for
//! one interactive session only.

use anyhow::{anyhow, Result};

pub const SERVICE: &str = "ModelRelay";

#[derive(Debug, Clone, Default)]
pub struct CredentialStore;

impl CredentialStore {
    pub fn new() -> Self {
        Self
    }

    pub fn account(server: &str, username: &str) -> String {
        format!("{}|{}", server.trim_end_matches('/'), username)
    }

    pub fn get(&self, server: &str, username: &str) -> Option<String> {
        platform::get(SERVICE, &Self::account(server, username))
    }

    pub fn set(&self, server: &str, username: &str, token: &str) -> Result<()> {
        platform::set(SERVICE, &Self::account(server, username), token)
            .map_err(|error| anyhow!("无法写入系统凭据库：{error}"))
    }

    pub fn delete(&self, server: &str, username: &str) -> Result<()> {
        platform::delete(SERVICE, &Self::account(server, username))
            .map_err(|error| anyhow!("无法删除系统凭据：{error}"))
    }

    pub fn is_available(&self) -> bool {
        platform::available()
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io;

    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn target(service: &str, account: &str) -> String {
        format!("{service}:{account}")
    }

    pub fn available() -> bool {
        true
    }

    pub fn get(service: &str, account: &str) -> Option<String> {
        let target_name = wide(&target(service, account));
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: the target is a null-terminated buffer that outlives the call;
        // on success Windows owns a credential block that we free exactly once.
        let ok = unsafe { CredReadW(target_name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if ok == 0 || credential.is_null() {
            return None;
        }
        let token = unsafe {
            let entry = &*credential;
            if entry.CredentialBlob.is_null() {
                None
            } else {
                let bytes = std::slice::from_raw_parts(
                    entry.CredentialBlob,
                    entry.CredentialBlobSize as usize,
                );
                String::from_utf8(bytes.to_vec()).ok()
            }
        };
        unsafe { CredFree(credential as *const c_void) };
        token
    }

    pub fn set(service: &str, account: &str, token: &str) -> io::Result<()> {
        let target_name = wide(&target(service, account));
        let user_name = wide(account);
        let mut blob = token.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target_name.as_ptr() as *mut u16,
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user_name.as_ptr() as *mut u16,
        };
        // SAFETY: every pointer refers to a live local buffer for the call.
        let ok = unsafe { CredWriteW(&credential, 0) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn delete(service: &str, account: &str) -> io::Result<()> {
        let target_name = wide(&target(service, account));
        // SAFETY: null-terminated target buffer; no other contracts.
        let ok = unsafe { CredDeleteW(target_name.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let error = io::Error::last_os_error();
            // ERROR_NOT_FOUND: deleting a missing entry is fine.
            if error.raw_os_error() == Some(1168) {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::io;
    use std::process::{Command, Stdio};

    fn run(args: &[&str]) -> Option<std::process::Output> {
        Command::new("security")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()
    }

    pub fn available() -> bool {
        Command::new("security")
            .arg("-h")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    pub fn get(_service: &str, account: &str) -> Option<String> {
        let output = run(&[
            "find-generic-password",
            "-s",
            SERVICE_ARG,
            "-a",
            account,
            "-w",
        ])?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let token = text.trim_end_matches(['\r', '\n']);
        if token.is_empty() {
            None
        } else {
            Some(token.to_owned())
        }
    }

    pub fn set(_service: &str, account: &str, token: &str) -> io::Result<()> {
        let output = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                SERVICE_ARG,
                "-a",
                account,
                "-w",
                token,
            ])
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }

    pub fn delete(_service: &str, account: &str) -> io::Result<()> {
        let output = Command::new("security")
            .args(["delete-generic-password", "-s", SERVICE_ARG, "-a", account])
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }

    const SERVICE_ARG: &str = super::SERVICE;
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::io::{self, Write};
    use std::process::{Command, Stdio};

    pub fn available() -> bool {
        Command::new("secret-tool")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    fn attributes(service: &str, account: &str) -> Vec<String> {
        vec![
            String::from("service"),
            service.to_owned(),
            String::from("account"),
            account.to_owned(),
        ]
    }

    pub fn get(_service: &str, account: &str) -> Option<String> {
        let output = Command::new("secret-tool")
            .arg("lookup")
            .args(attributes(SERVICE_ARG, account))
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let token = text.trim_end_matches(['\r', '\n']);
        if token.is_empty() {
            None
        } else {
            Some(token.to_owned())
        }
    }

    pub fn set(_service: &str, account: &str, token: &str) -> io::Result<()> {
        let mut child = Command::new("secret-tool")
            .arg("store")
            .arg("--label=Relay Downloader")
            .args(attributes(SERVICE_ARG, account))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        {
            let stdin = child.stdin.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::BrokenPipe, "secret-tool stdin unavailable")
            })?;
            stdin.write_all(token.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }

    pub fn delete(_service: &str, account: &str) -> io::Result<()> {
        let output = Command::new("secret-tool")
            .arg("clear")
            .args(attributes(SERVICE_ARG, account))
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }

    const SERVICE_ARG: &str = super::SERVICE;
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use std::io;

    pub fn available() -> bool {
        false
    }

    pub fn get(_service: &str, _account: &str) -> Option<String> {
        None
    }

    pub fn set(_service: &str, _account: &str, _token: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "系统凭据库不可用",
        ))
    }

    pub fn delete(_service: &str, _account: &str) -> io::Result<()> {
        Ok(())
    }
}

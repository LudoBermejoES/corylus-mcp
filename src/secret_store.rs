//! Secrets in the store of the system: the macOS Keychain and the Windows
//! Credential Manager. Corylus and the bridge are different programs and read
//! the same items.
//!
//! The store protects the files of the user, their copies and their backups.
//! Another program that runs as the same user can read the items.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;

/// Whoever owns an item: a data folder, by its name, which is the identifier of
/// the app. The installed Corylus and the test ones have different items.
///
/// Any other folder name belongs to a test, and its items stay in memory.
#[derive(Debug, Clone)]
pub struct SecretStore {
    service: String,
}

static MEMORY: Mutex<Option<HashMap<(String, String), String>>> = Mutex::new(None);

impl SecretStore {
    pub fn for_data_dir(app_data: &Path) -> Self {
        let name = app_data.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if name.starts_with(crate::endpoint::APP_IDENTIFIER) {
            Self { service: name.into() }
        } else {
            Self { service: app_data.to_string_lossy().into_owned() }
        }
    }

    fn in_memory(&self) -> bool {
        !cfg!(any(target_os = "macos", windows)) || !self.service.starts_with(crate::endpoint::APP_IDENTIFIER)
    }

    /// `None` only when the store answers that there is no such item.
    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        if self.in_memory() {
            let memory = MEMORY.lock().unwrap_or_else(|p| p.into_inner());
            return Ok(memory.as_ref().and_then(|m| m.get(&(self.service.clone(), key.into())).cloned()));
        }
        os::get(&self.service, key)
    }

    /// Store `value` and read it back.
    pub fn set(&self, key: &str, value: &str) -> io::Result<()> {
        if self.in_memory() {
            let mut memory = MEMORY.lock().unwrap_or_else(|p| p.into_inner());
            memory.get_or_insert_default().insert((self.service.clone(), key.into()), value.into());
            return Ok(());
        }
        for part in [self.service.as_str(), key, value] {
            // `security` reads a command line; nothing here needs quoting.
            if part.is_empty() || !part.chars().all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c)) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "a secret has letters, digits, '.', '-' and '_' only"));
            }
        }
        os::set(&self.service, key, value)?;
        match os::get(&self.service, key)? {
            Some(stored) if stored == value => Ok(()),
            _ => Err(io::Error::other("the secret store did not keep the value")),
        }
    }

    /// Nothing to delete is not an error.
    pub fn delete(&self, key: &str) -> io::Result<()> {
        if self.in_memory() {
            if let Some(m) = MEMORY.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                m.remove(&(self.service.clone(), key.into()));
            }
            return Ok(());
        }
        os::delete(&self.service, key)
    }
}

/// Through `/usr/bin/security`, and not the API: for the Keychain an app signed
/// ad hoc is another program in each version, and it would ask the user for the
/// login password after every update. `security` is signed by Apple.
#[cfg(target_os = "macos")]
mod os {
    use std::io::{self, Read, Write};
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    /// `errSecItemNotFound`, as `security` exits with it.
    const NOT_FOUND: i32 = 44;
    /// Time for the user to unlock the Keychain.
    const TIMEOUT: Duration = Duration::from_secs(60);

    fn security(args: &[&str], input: &str) -> io::Result<Output> {
        let mut child = Command::new("/usr/bin/security")
            .args(args)
            // Another HOME, as tests have, hides the Keychain of the user.
            .env_remove("HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Dropped at once: `security -i` ends at the end of its input.
        child.stdin.take().expect("piped").write_all(input.as_bytes())?;
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the Keychain did not answer"));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        child.stdout.take().expect("piped").read_to_end(&mut stdout)?;
        child.stderr.take().expect("piped").read_to_end(&mut stderr)?;
        Ok(Output { status, stdout, stderr })
    }

    fn failure(out: &Output) -> io::Error {
        io::Error::other(format!("Keychain: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }

    pub fn get(service: &str, key: &str) -> io::Result<Option<String>> {
        let out = security(&["find-generic-password", "-s", service, "-a", key, "-w"], "")?;
        match out.status.code() {
            Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string())),
            Some(NOT_FOUND) => Ok(None),
            _ => Err(failure(&out)),
        }
    }

    pub fn set(service: &str, key: &str, value: &str) -> io::Result<()> {
        let out = security(&["-i"], &format!("add-generic-password -U -s {service} -a {key} -w {value}\n"))?;
        if out.status.success() { Ok(()) } else { Err(failure(&out)) }
    }

    pub fn delete(service: &str, key: &str) -> io::Result<()> {
        let out = security(&["delete-generic-password", "-s", service, "-a", key], "")?;
        match out.status.code() {
            Some(0 | NOT_FOUND) => Ok(()),
            _ => Err(failure(&out)),
        }
    }
}

#[cfg(windows)]
mod os {
    use std::io;
    use std::ptr;

    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn target(service: &str, key: &str) -> Vec<u16> {
        wide(&format!("{service}/{key}"))
    }

    fn not_found(e: &io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
    }

    pub fn get(service: &str, key: &str) -> io::Result<Option<String>> {
        let target = target(service, key);
        let mut found: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: `target` ends in 0 and `found` is freed after its blob is copied.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
                let e = io::Error::last_os_error();
                return if not_found(&e) { Ok(None) } else { Err(e) };
            }
            let c = &*found;
            let blob = if c.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(found.cast());
            String::from_utf8(blob).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
    }

    pub fn set(service: &str, key: &str, value: &str) -> io::Result<()> {
        let mut target = target(service, key);
        let mut user = wide(key);
        let mut blob = value.as_bytes().to_vec();
        // SAFETY: every field of the struct may be zero, and the pointers outlive the call.
        unsafe {
            let mut c: CREDENTIALW = std::mem::zeroed();
            c.Type = CRED_TYPE_GENERIC;
            c.TargetName = target.as_mut_ptr();
            c.UserName = user.as_mut_ptr();
            c.CredentialBlob = blob.as_mut_ptr();
            c.CredentialBlobSize = blob.len() as u32;
            c.Persist = CRED_PERSIST_LOCAL_MACHINE;
            if CredWriteW(&c, 0) == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }
    }

    pub fn delete(service: &str, key: &str) -> io::Result<()> {
        let target = target(service, key);
        // SAFETY: `target` ends in 0.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if not_found(&e) { Ok(()) } else { Err(e) }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod os {
    use std::io;

    pub fn get(_: &str, _: &str) -> io::Result<Option<String>> {
        unreachable!("in memory on this system")
    }
    pub fn set(_: &str, _: &str, _: &str) -> io::Result<()> {
        unreachable!("in memory on this system")
    }
    pub fn delete(_: &str, _: &str) -> io::Result<()> {
        unreachable!("in memory on this system")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(dir: &Path) {
        let store = SecretStore::for_data_dir(dir);
        assert_eq!(store.get("one").unwrap(), None);
        store.delete("one").unwrap();
        store.set("one", "first").unwrap();
        store.set("one", "second").unwrap();
        assert_eq!(SecretStore::for_data_dir(dir).get("one").unwrap().as_deref(), Some("second"));
        assert_eq!(store.get("two").unwrap(), None);
        store.delete("one").unwrap();
        assert_eq!(store.get("one").unwrap(), None);
    }

    #[test]
    fn a_folder_of_a_test_keeps_its_items_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SecretStore::for_data_dir(dir.path()).in_memory());
        round_trip(dir.path());
    }

    /// The real store, with an item of its own that it deletes.
    #[test]
    fn the_store_of_the_system_keeps_replaces_and_deletes() {
        round_trip(Path::new(&format!("/x/{}.test-{}", crate::endpoint::APP_IDENTIFIER, std::process::id())));
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_value_that_needs_quoting_is_refused() {
        let store = SecretStore::for_data_dir(Path::new("/x/com.corylus.app.test-quoting"));
        assert_eq!(store.set("one", "a b\nc").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(store.get("one").unwrap(), None);
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The user's default environment for apps the Driver launches.
//!
//! A Windows process passes its own environment block to every process it
//! starts. `ShellExecuteExW` cannot take a different block, `CreateProcessW`
//! and `CreateProcessAsUserW` inherit the caller's block when given none, and
//! a host that embeds the Driver may start it with a cleared, allowlisted
//! environment. An app started by `launch_app` from such a Driver would then
//! run without `USERPROFILE`, `HOMEDRIVE`/`HOMEPATH`, `USERNAME`,
//! `PROGRAMFILES` and the other variables every app started from Explorer
//! has, and apps that resolve their data or config directories from them
//! fail (for example a browser's native messaging hosts).
//!
//! [`complete_process_environment`] runs once at Driver start, before any
//! other thread exists. It builds the account's default environment with
//! `CreateEnvironmentBlock(token, bInherit = FALSE)`, which holds only the
//! registry-defined system and user variables Explorer gives apps (nothing
//! from the launching host), and adds each variable the process does not
//! already have. Variables the launcher set are kept, so its `PATH`, `TEMP`
//! and Driver settings win. Driver configuration (`CUA_*`) is never taken
//! from the registry: it stays under the launcher's control. Every launch
//! path then passes the completed environment on.

/// One `NAME=VALUE` entry of an environment block, as UTF-16 units.
pub(crate) type EnvironmentEntry = (Vec<u16>, Vec<u16>);

/// Parse a Windows environment block (`NAME=VALUE\0...\0\0`, UTF-16) into
/// name and value pairs. Per-drive working-directory entries (`=C:=C:\`) and
/// malformed entries are skipped. Pure so its tests run on any host.
pub(crate) fn parse_environment_block(block: &[u16]) -> Vec<EnvironmentEntry> {
    let equals = u16::from(b'=');
    block
        .split(|unit| *unit == 0)
        .take_while(|entry| !entry.is_empty())
        .filter_map(|entry| {
            // Search from index 1: a leading `=` is part of a hidden name.
            let separator = entry.iter().skip(1).position(|unit| *unit == equals)? + 1;
            let (name, value) = entry.split_at(separator);
            if name.first() == Some(&equals) {
                return None;
            }
            Some((name.to_vec(), value[1..].to_vec()))
        })
        .collect()
}

/// Whether a registry default may fill `name`. Driver settings stay under the
/// launcher's control.
pub(crate) fn fillable_from_user_defaults(name: &[u16]) -> bool {
    let prefix: Vec<u16> = "CUA_".encode_utf16().collect();
    let upper: Vec<u16> = name
        .iter()
        .take(prefix.len())
        .map(|unit| match *unit {
            unit @ 0x61..=0x7a => unit - 0x20,
            unit => unit,
        })
        .collect();
    !name.is_empty() && upper != prefix
}

/// Add every variable of the account's default environment that this
/// process does not already have. Call once at process start, before other
/// threads run. Failures leave the environment unchanged and are reported on
/// standard error: launches then behave as before.
#[cfg(target_os = "windows")]
pub fn complete_process_environment() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let entries = match user_default_environment() {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("[cua-driver] user default environment unavailable: {error}");
            return;
        }
    };
    for (name, value) in entries {
        if !fillable_from_user_defaults(&name) {
            continue;
        }
        let name = OsString::from_wide(&name);
        // Windows environment names are case-insensitive, and so is this
        // lookup.
        if std::env::var_os(&name).is_none() {
            std::env::set_var(&name, OsString::from_wide(&value));
        }
    }
}

#[cfg(target_os = "windows")]
fn user_default_environment() -> Result<Vec<EnvironmentEntry>, String> {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY};
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
            &mut token,
        )
    }
    .map_err(|error| format!("OpenProcessToken failed: {error}"))?;
    let mut block: *mut c_void = std::ptr::null_mut();
    let created = unsafe { CreateEnvironmentBlock(&mut block, Some(token), false) };
    unsafe {
        let _ = CloseHandle(token);
    }
    created.map_err(|error| format!("CreateEnvironmentBlock failed: {error}"))?;
    if block.is_null() {
        return Err("CreateEnvironmentBlock returned no block".to_owned());
    }
    // The block ends at the first empty entry: two consecutive NULs.
    let units = block as *const u16;
    let mut length = 0usize;
    unsafe {
        while !(*units.add(length) == 0 && *units.add(length + 1) == 0) {
            length += 1;
        }
    }
    let entries = parse_environment_block(unsafe { std::slice::from_raw_parts(units, length + 2) });
    unsafe {
        let _ = DestroyEnvironmentBlock(block);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn parses_entries_and_skips_drive_directories() {
        let block = wide("=C:=C:\\work\0USERPROFILE=C:\\Users\\ada\0Path=C:\\a;C:\\b\0EMPTY=\0\0");
        let entries = parse_environment_block(&block);
        assert_eq!(
            entries,
            vec![
                (wide("USERPROFILE"), wide("C:\\Users\\ada")),
                (wide("Path"), wide("C:\\a;C:\\b")),
                (wide("EMPTY"), wide("")),
            ]
        );
    }

    #[test]
    fn keeps_equals_signs_inside_values() {
        let block = wide("OPTS=a=b=c\0\0");
        assert_eq!(
            parse_environment_block(&block),
            vec![(wide("OPTS"), wide("a=b=c"))]
        );
    }

    #[test]
    fn empty_block_has_no_entries() {
        assert!(parse_environment_block(&wide("\0\0")).is_empty());
    }

    #[test]
    fn driver_settings_are_not_filled_from_the_registry() {
        assert!(!fillable_from_user_defaults(&wide(
            "CUA_DRIVER_TELEMETRY_ENABLED"
        )));
        assert!(!fillable_from_user_defaults(&wide("cua_driver_anything")));
        assert!(fillable_from_user_defaults(&wide("USERPROFILE")));
        assert!(fillable_from_user_defaults(&wide("CUAX")));
        assert!(!fillable_from_user_defaults(&wide("")));
    }
}

/// End to end on a real Windows account: a Driver started with a cleared
/// environment passes the account's `USERPROFILE` to the apps it launches.
#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use std::process::Command;

    use super::complete_process_environment;

    const CHILD_FLAG: &str = "CUA_DRIVER_TEST_USER_ENVIRONMENT_CHILD";

    fn system_cmd() -> std::path::PathBuf {
        let root = std::env::var_os("SYSTEMROOT").unwrap_or_else(|| "C:\\Windows".into());
        std::path::Path::new(&root).join("System32").join("cmd.exe")
    }

    #[test]
    fn launched_app_sees_user_profile_when_driver_environment_was_cleared() {
        if std::env::var_os(CHILD_FLAG).is_some() {
            // This process plays a Driver started by a host that cleared its
            // environment.
            assert!(
                std::env::var_os("USERPROFILE").is_none(),
                "the test Driver must start without USERPROFILE"
            );
            complete_process_environment();
            // Launch an app the way every launch path does: no explicit
            // environment block, so it inherits this process's environment.
            let output = Command::new(system_cmd())
                .args(["/d", "/c", "set USERPROFILE"])
                .output()
                .expect("launch cmd.exe");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.trim_start().starts_with("USERPROFILE="),
                "launched app lacks USERPROFILE: {stdout}"
            );
            assert!(stdout.trim().len() > "USERPROFILE=".len());
            return;
        }
        let test_name = format!(
            "{}::launched_app_sees_user_profile_when_driver_environment_was_cleared",
            module_path!()
                .split_once("::")
                .map(|(_, path)| path)
                .unwrap_or(module_path!())
        );
        let mut driver = Command::new(std::env::current_exe().expect("test executable"));
        driver
            .args(["--exact", &test_name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(CHILD_FLAG, "1");
        if let Some(root) = std::env::var_os("SYSTEMROOT") {
            driver.env("SYSTEMROOT", root);
        }
        let output = driver.output().expect("start the test Driver");
        assert!(
            output.status.success(),
            "test Driver failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("1 passed"),
            "the child test did not run:\n{stdout}"
        );
    }
}

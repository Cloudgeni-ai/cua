// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ElectronJS: detect Electron apps and evaluate JS via CDP inspector.

use std::collections::HashSet;
use std::time::Duration;

use super::cdp_client::{listening_ports, CdpClient};

pub struct ElectronJs;

impl ElectronJs {
    /// Returns true if the process at `pid` is an Electron app: an `.app`
    /// bundle containing its executable ships the Electron framework.
    ///
    /// Action tools ask this before every click, key and scroll, so it reads
    /// the executable path with one `proc_pidpath` call instead of listing
    /// running apps and spawning `ps`.
    pub fn is_electron(pid: i32) -> bool {
        crate::apps::path_of_pid(pid).is_some_and(|exe| ships_electron(std::path::Path::new(&exe)))
    }

    /// Evaluate JavaScript in the Electron app's main (Node.js) process at
    /// `pid` through its inspector, opening it with SIGUSR1 when no inspector
    /// is listening yet. Apps built with the inspector fuse off refuse.
    pub async fn execute_main(javascript: &str, pid: i32) -> anyhow::Result<String> {
        let existing_ports = listening_ports(pid).await;
        for &port in &existing_ports {
            if CdpClient::is_node_inspector(port).await {
                return CdpClient::evaluate_node(javascript, port).await;
            }
        }
        request_inspector(pid)?;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            for port in listening_ports(pid).await {
                if !existing_ports.contains(&port) && CdpClient::is_node_inspector(port).await {
                    return CdpClient::evaluate_node(javascript, port).await;
                }
            }
        }
        anyhow::bail!("no Node inspector for Electron pid {pid} (the app may disable it)")
    }

    /// Evaluate JavaScript in the Electron app at `pid` via CDP.
    pub async fn execute(javascript: &str, pid: i32) -> anyhow::Result<String> {
        // Only inspect listeners owned by the requested process. Probing common
        // CDP ports globally can execute JavaScript in an unrelated browser.
        let existing_ports = listening_ports(pid).await;
        for &port in &existing_ports {
            if CdpClient::is_available(port).await {
                return CdpClient::evaluate(javascript, port).await;
            }
        }

        // Snapshot current ports, then ask the app to open the inspector.
        let before_ports: HashSet<u16> = existing_ports.iter().cloned().collect();

        request_inspector(pid).map_err(|error| {
            anyhow::anyhow!("{error}. Try launching with --remote-debugging-port.")
        })?;

        // Poll for a new process-owned port.
        let mut new_port: Option<u16> = None;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let current = listening_ports(pid).await;
            for &p in &current {
                if !before_ports.contains(&p) && CdpClient::is_available(p).await {
                    new_port = Some(p);
                    break;
                }
            }
            if new_port.is_some() {
                break;
            }
        }

        let port = new_port.ok_or_else(|| {
            anyhow::anyhow!(
                "Could not find Electron inspector port for pid {pid}. \
                             Try launching with --inspect or --remote-debugging-port."
            )
        })?;

        CdpClient::evaluate(javascript, port).await
    }
}

/// Ask `pid` to open its Node inspector with SIGUSR1. Electron installs no
/// handler when the app's inspector fuse is off, and the signal's default
/// action would then end the app, so it is sent only to a process that
/// catches it.
fn request_inspector(pid: i32) -> anyhow::Result<()> {
    if !catches_signal(pid, libc::SIGUSR1) {
        anyhow::bail!("Electron pid {pid} does not open a Node inspector (the app may disable it)");
    }
    // SAFETY: kill takes no pointers.
    unsafe {
        libc::kill(pid, libc::SIGUSR1);
    }
    Ok(())
}

/// Whether `pid` has a handler for `signal`, from `kp_proc.p_sigcatch` in the
/// `kinfo_proc` that `KERN_PROC_PID` returns. False when it cannot be read.
fn catches_signal(pid: i32, signal: libc::c_int) -> bool {
    // sizeof(struct kinfo_proc) and offsetof(kp_proc.p_sigcatch) in
    // <sys/sysctl.h>, the same on arm64 and x86_64. libc does not define it.
    const KINFO_PROC_SIZE: usize = 648;
    const P_SIGCATCH: usize = 236;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut info = [0_u8; KINFO_PROC_SIZE];
    let mut size = KINFO_PROC_SIZE;
    // SAFETY: `info` holds `size` writable bytes, on a stack MIB of length 4.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size != KINFO_PROC_SIZE {
        return false;
    }
    let caught = info[P_SIGCATCH..P_SIGCATCH + 4]
        .try_into()
        .map_or(0, u32::from_ne_bytes);
    caught & (1 << (signal - 1)) != 0
}

/// Whether any `.app` bundle containing `exe` ships the Electron framework.
fn ships_electron(exe: &std::path::Path) -> bool {
    exe.ancestors()
        .filter(|dir| dir.extension().is_some_and(|ext| ext == "app"))
        .any(|bundle| {
            bundle
                .join("Contents/Frameworks/Electron Framework.framework")
                .exists()
        })
}

#[cfg(test)]
mod electron_detection_tests {
    use super::ships_electron;

    #[test]
    fn finds_the_framework_in_the_bundle_that_contains_the_executable() {
        let root = std::env::temp_dir().join(format!("electron-detect-{}", std::process::id()));
        let app = root.join("Chat.app/Contents");
        std::fs::create_dir_all(app.join("MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Frameworks/Electron Framework.framework")).unwrap();
        let helper = app.join("Frameworks/Chat Helper.app/Contents/MacOS");
        std::fs::create_dir_all(&helper).unwrap();
        let native = root.join("Notes.app/Contents/MacOS");
        std::fs::create_dir_all(&native).unwrap();

        assert!(ships_electron(&app.join("MacOS/Chat")));
        assert!(ships_electron(&helper.join("Chat Helper")));
        assert!(!ships_electron(&native.join("Notes")));
        assert!(!ships_electron(std::path::Path::new("/usr/bin/true")));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, ExitStatus, Stdio};

    use super::*;

    /// A shell that runs `setup`, then waits about 10 s to be signalled.
    /// Returns once `setup` has taken effect.
    fn waiting_shell(setup: &str) -> Child {
        let script = format!("{setup} echo ready; for _ in $(seq 100); do sleep 0.1; done");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    /// How a `waiting_shell` had ended, if it had, after each inspector route
    /// ran against it. Neither route can succeed: a shell opens no inspector.
    async fn exits_after_each_route(setup: &str) -> [Option<ExitStatus>; 2] {
        let mut exits = [None; 2];
        for (exit, main_process) in exits.iter_mut().zip([true, false]) {
            let mut app = waiting_shell(setup);
            let pid = app.id() as i32;
            let reply = if main_process {
                ElectronJs::execute_main("1", pid).await
            } else {
                ElectronJs::execute("1", pid).await
            };
            *exit = app.try_wait().unwrap();
            let _ = app.kill();
            let _ = app.wait();
            assert!(reply.is_err());
        }
        exits
    }

    #[tokio::test]
    async fn a_process_without_a_sigusr1_handler_survives_both_inspector_routes() {
        assert_eq!(exits_after_each_route("").await, [None, None]);
    }

    #[tokio::test]
    async fn both_inspector_routes_signal_a_process_that_handles_sigusr1() {
        let codes = exits_after_each_route("trap 'exit 7' USR1;")
            .await
            .map(|exit| exit.and_then(|status| status.code()));
        assert_eq!(codes, [Some(7), Some(7)]);
    }
}

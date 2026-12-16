//! Optional, local-only backend for builds without a notarized LaunchDaemon.
//! macOS authorizes one fixed pair of pmset operations. There is no persistent
//! installer, sudoers change, or privileged executable in a writable directory.
use crate::i18n::tr;
use openlid_core::platform::{PlatformError, PowerController};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

/// The only dynamic shell input is the numeric PID of our own pipe reader.
/// Set up cleanup before changing pmset. The waiter inherits no pipes from
/// AppleScript, so authorization returns immediately after the shell starts.
/// If OpenLid exits unexpectedly, the kernel closes the pipe and cat exits.
fn session_script(pid: u32) -> String {
    format!(
        r#"kill -0 {pid} || exit 1
/usr/bin/pmset -g | /usr/bin/grep -Eq '^[[:space:]]*SleepDisabled[[:space:]]+0[[:space:]]*$' || exit 1
trap '/usr/bin/pmset -a disablesleep 0' EXIT
/usr/bin/pmset -a disablesleep 1 || exit 1
(
    trap '' HUP
    trap '/usr/bin/pmset -a disablesleep 0' EXIT
    trap 'exit 1' TERM INT
    kill -0 {pid} && /usr/bin/caffeinate -i -w {pid}
) </dev/null >/dev/null 2>&1 &
kill -0 $! || exit 1
trap - EXIT"#
    )
}

fn sleep_disabled() -> Result<bool, PlatformError> {
    let output = Command::new("/usr/bin/pmset").arg("-g").output()?;
    if output.status.success() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("SleepDisabled") {
                match words.next() {
                    Some("0") => return Ok(false),
                    Some("1") => return Ok(true),
                    _ => break,
                }
            }
        }
    }
    Err(PlatformError::Native("Cannot read SleepDisabled".into()))
}

fn wait_for(disabled: bool) -> Result<(), PlatformError> {
    for _ in 0..25 {
        if sleep_disabled()? == disabled {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Err(PlatformError::Native("SleepDisabled did not change".into()))
}

struct Lease(Child);

impl Lease {
    fn new() -> std::io::Result<Self> {
        Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map(Self)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Child::wait closes our write end first.
        let _ = self.0.wait();
    }
}

#[derive(Default)]
pub struct LocalSession(Mutex<SessionState>);

#[derive(Default)]
struct SessionState {
    lease: Option<Lease>,
    awaiting_release: bool,
}

impl PowerController for LocalSession {
    fn prevent_sleep(&self) -> Result<(), PlatformError> {
        let mut state = self.0.lock().unwrap();
        if state.lease.is_some() {
            return Ok(());
        }
        if sleep_disabled()? {
            // Don't adopt (or later undo) a system setting we didn't make.
            return Err(PlatformError::Native(
                "Sleep already disabled externally".into(),
            ));
        }
        let owner = Lease::new()?;
        let script = session_script(owner.0.id());
        let prompt = tr(
            "OpenLid needs permission to temporarily prevent sleep with the lid closed.",
            "OpenLid 需要授权，才能在本次合盖期间阻止 Mac 睡眠。",
        );
        const AUTHORIZE: &str = "do shell script (item 1 of argv) with prompt (item 2 of argv) with administrator privileges";
        let status = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                AUTHORIZE,
                "-e",
                "end run",
                &script,
                prompt,
            ])
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(PlatformError::Native(
                "Authorization declined or failed".into(),
            ));
        }
        wait_for(true)?;
        state.lease = Some(owner);
        Ok(())
    }

    fn session_ended(&self) -> bool {
        // Only treat a definite zero as an early release. A failed read
        // must never make us abandon cleanup of an active session.
        matches!(sleep_disabled(), Ok(false))
    }

    fn allow_sleep(&self) -> Result<(), PlatformError> {
        let mut state = self.0.lock().unwrap();
        if state.lease.take().is_some() {
            state.awaiting_release = true;
        }
        if state.awaiting_release {
            wait_for(false)?;
            state.awaiting_release = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_lease_triggers_cleanup_without_privileges() {
        // Exercise the exact waiter and cleanup logic with a harmless mock.
        // No system power writes, no authentication, no background services.
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let owner = Lease::new().unwrap();
        let script = session_script(owner.0.id())
            .replace("/usr/bin/pmset -g", "echo 'SleepDisabled 0'")
            .replace("/usr/bin/pmset -a disablesleep 0", "echo off >> record")
            .replace("/usr/bin/pmset -a disablesleep 1", "echo on >> record")
            .replace("/usr/bin/caffeinate -i -w", "while kill -0")
            .replace("\n) </dev/null", "; do /bin/sleep 0.02; done\n) </dev/null");
        assert!(!script.contains("pmset"));
        assert!(!script.contains("caffeinate"));
        let status = Command::new("/bin/sh")
            .args(["-c", &script])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let check = |expected: &str| {
            for _ in 0..100 {
                if std::fs::read_to_string(&record).unwrap_or_default() == expected {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("expected {expected:?} in mock log");
        };
        check("on\n");
        drop(owner);
        check("on\noff\n");
    }
}

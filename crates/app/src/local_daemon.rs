//! Local, administrator-installed backend for this fork. All elevated steps
//! are embedded in the client. No user-writable script is run as root.
use crate::{control_server::APP_BUNDLE_ID, helper_client::HelperClient, i18n::tr};
use anyhow::{ensure, Context, Result};
use core_foundation::{base::TCFType, string::CFString};
use core_foundation_sys::base::CFRelease;
use openlid_core::platform::{PlatformError, PowerController};
use security_framework_sys::code_signing::{
    SecCodeCheckValidity, SecCodeCopySelf, SecRequirementCreateWithString,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

pub const LABEL: &str = "io.github.rainwatcher2077.openlid.helper";
const HELPER: &str = "/Library/PrivilegedHelperTools/io.github.rainwatcher2077.openlid.helper";
const PLIST: &str = "/Library/LaunchDaemons/io.github.rainwatcher2077.openlid.helper.plist";
const MARKER: &str = "/Library/PrivilegedHelperTools/io.github.rainwatcher2077.openlid.active";
const TEMPLATE: &str = include_str!("../../../resources/local-daemon/helper.plist");
const INSTALLER: &str = include_str!("../../../resources/local-daemon/manage.sh");
static SESSION: Mutex<Option<HelperClient>> = Mutex::new(None);

fn digest(path: &Path) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(fs::read(path)?)))
}

fn code_hash(path: &Path, id: &str) -> Result<String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(path)
        .output()?;
    let info = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.success()
            && info
                .lines()
                .any(|s| s.strip_prefix("Identifier=") == Some(id)),
        "Wrong code identifier for {id}"
    );
    let hash = info
        .lines()
        .find_map(|s| s.strip_prefix("CDHash="))
        .context("Missing CDHash")?;
    ensure!(
        hash.len() == 40 && hash.bytes().all(|c| c.is_ascii_hexdigit()),
        "Invalid CDHash"
    );
    Ok(hash.to_owned())
}

fn requirement(id: &str, hash: &str) -> String {
    format!(r#"identifier "{id}" and cdhash H"{hash}""#)
}

// Make sure that a .app replaced while we are running can't cause us to
// authorize different code in the launchd plist.
fn check_self(hash: &str) -> Result<()> {
    let text = CFString::new(&requirement(APP_BUNDLE_ID, hash));
    let mut req = std::ptr::null_mut();
    let mut running = std::ptr::null_mut();
    // SAFETY: text is alive throughout, the out-pointers are writable and
    // both owned references are released even after a failed check.
    let ok = unsafe {
        let ok = SecRequirementCreateWithString(text.as_concrete_TypeRef(), 0, &mut req) == 0
            && SecCodeCopySelf(0, &mut running) == 0
            && SecCodeCheckValidity(running, 0, req) == 0;
        if !running.is_null() {
            CFRelease(running.cast())
        }
        if !req.is_null() {
            CFRelease(req.cast())
        }
        ok
    };
    ensure!(ok, "Application was replaced. Restart OpenLid.");
    Ok(())
}

pub fn helper_requirement() -> Result<String> {
    // Use the matched, root-owned installed helper for the peer pin.
    let path = Path::new(HELPER);
    ensure!(
        protected(path) && digest(path)? == expected_digest()?,
        "Untrusted helper"
    );
    Ok(requirement(LABEL, &code_hash(path, LABEL)?))
}

fn expected_digest() -> Result<&'static str> {
    option_env!("OPENLID_HELPER_SHA256")
        .filter(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()))
        .context("Rebuild using PROFILE=daemon")
}

fn plist() -> Result<String> {
    // SAFETY: getuid takes no arguments or mutable state.
    let uid = unsafe { libc::getuid() };
    ensure!(uid > 0, "Run as the account that will use OpenLid");
    let hash = code_hash(&std::env::current_exe()?, APP_BUNDLE_ID)?;
    check_self(&hash)?;
    Ok(TEMPLATE
        .replace("__UID__", &uid.to_string())
        .replace("__CDHASH__", &hash))
}

fn protected(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|s| s.is_file() && s.uid() == 0 && s.nlink() == 1 && s.mode() & 0o022 == 0)
}

fn registered() -> bool {
    Command::new("/bin/launchctl")
        .arg("print")
        .arg(format!("system/{LABEL}"))
        .output()
        .is_ok_and(|o| o.status.success())
}

fn inspect() -> Result<&'static str> {
    let (binary, job) = (Path::new(HELPER), Path::new(PLIST));
    if !binary.try_exists()?
        && !job.try_exists()?
        && !Path::new(MARKER).try_exists()?
        && !registered()
    {
        return Ok("missing");
    }
    ensure!(
        protected(binary) && protected(job),
        "Incomplete installation"
    );
    if digest(binary)? != expected_digest()?
        || fs::read_to_string(job)?.trim_end() != plist()?.trim_end()
    {
        return Ok("outdated");
    }
    ensure!(registered(), "Not registered with launchd");
    Ok("ready")
}

pub fn status() -> &'static str {
    inspect().unwrap_or("unavailable")
}

fn script(source: Option<&Path>, job: &str) -> Result<String> {
    let (action, path, sha) = if let Some(p) = source {
        let path = p.to_str().context("Invalid helper path")?;
        ensure!(
            p.is_absolute() && !path.chars().any(char::is_control),
            "Invalid helper path"
        );
        ("install", path.replace('\'', "'\\''"), expected_digest()?)
    } else {
        ("uninstall", String::new(), "")
    };
    Ok(format!(
        "ACTION={action}\nSOURCE='{path}'\nEXPECTED_SHA='{sha}'\n{}",
        INSTALLER.replace("__PLIST__", job.trim_end())
    ))
}

fn verified_source() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let bundle = exe.ancestors().nth(3).context("Missing .app bundle")?;
    ensure!(
        bundle.extension().is_some_and(|s| s == "app"),
        "Run the .app build"
    );
    let source = exe.with_file_name("openlid-helper");
    ensure!(
        digest(&source)? == expected_digest()?,
        "Bundled helper checksum mismatch"
    );
    code_hash(&source, LABEL)?;
    ensure!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle)
            .status()?
            .success(),
        "Bundle signature invalid"
    );
    Ok(source)
}

fn install_script() -> Result<String> {
    script(Some(&verified_source()?), &plist()?)
}

pub fn check_bundle() -> Result<()> {
    let cmd = install_script()?;
    ensure!(
        Command::new("/bin/sh")
            .args(["-nc", &cmd])
            .status()?
            .success(),
        "Invalid installer"
    );
    println!("Bundle, helper, signing requirements and installer verified");
    Ok(())
}

fn probe() -> Result<()> {
    let client = HelperClient::new()?;
    client.ping()?;
    Ok(())
}

pub fn manage(install: bool) -> Result<()> {
    let session = SESSION.lock().unwrap();
    ensure!(session.is_none(), "Stop sleep prevention first");
    match (install, status()) {
        (true, "ready") if probe().is_ok() => return Ok(()),
        (false, "missing") => return Ok(()),
        _ => {}
    }
    let (cmd, prompt) = if install {
        (
            install_script()?,
            tr(
                "OpenLid needs permission to install or update its system helper for this account.",
                "OpenLid 需要管理员授权，为当前用户安装或更新合盖防睡眠辅助程序。",
            ),
        )
    } else {
        (
            script(None, "")?,
            tr(
                "OpenLid needs permission to remove its system helper.",
                "OpenLid 需要管理员授权，才能卸载合盖防睡眠辅助程序。",
            ),
        )
    };
    const AUTH: &str = "do shell script (item 1 of argv) with prompt (item 2 of argv) with administrator privileges";
    let result = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            AUTH,
            "-e",
            "end run",
            &cmd,
            prompt,
        ])
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        result.status.success(),
        "Authorization cancelled or installation failed: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    if install {
        ensure!(
            inspect()? == "ready",
            "Check OpenLid in Login Items & Extensions"
        );
        probe().context("Helper failed to answer authenticated XPC ping")?;
    } else {
        ensure!(inspect()? == "missing", "Helper was not completely removed");
    }
    Ok(())
}

pub struct DaemonPower;

impl PowerController for DaemonPower {
    fn prevent_sleep(&self) -> Result<(), PlatformError> {
        let mut session = SESSION.lock().unwrap();
        if session.is_some() {
            return Ok(());
        }
        if status() != "ready" {
            return Err(PlatformError::HelperUnavailable);
        }
        let client = HelperClient::new().map_err(|e| PlatformError::Native(e.to_string()))?;
        // The daemon confirms pmset's read-back before acknowledging success.
        client.set_sleep_prevention(true)?;
        *session = Some(client);
        Ok(())
    }

    fn allow_sleep(&self) -> Result<(), PlatformError> {
        // Disconnect also triggers recovery if the normal OFF reply is lost.
        if let Some(client) = SESSION.lock().unwrap().take() {
            client.set_sleep_prevention(false)?;
        }
        Ok(())
    }

    fn session_ended(&self) -> bool {
        let session = SESSION.lock().unwrap();
        session
            .as_ref()
            .is_none_or(|c| c.is_unavailable() || matches!(c.get_status(), Ok(false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_is_embedded_and_uses_no_external_installer() {
        let cmd = script(None, "").unwrap();
        assert!(cmd.starts_with("ACTION=uninstall\nSOURCE=''\nEXPECTED_SHA=''\n"));
        assert!(!cmd.contains("__PLIST__"));
        assert!(Command::new("/bin/sh")
            .args(["-nc", &cmd])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn reject_relative_and_multiline_paths() {
        for path in ["relative", "/Apps/a\nb", "/Apps/a\rb", "/Apps/a\0b"] {
            assert!(script(Some(Path::new(path)), "")
                .unwrap_err()
                .to_string()
                .contains("Invalid helper path"));
        }
    }

    #[test]
    fn daemon_templates_match_profile() {
        for s in [LABEL, HELPER, APP_BUNDLE_ID, "__UID__", "__CDHASH__"] {
            assert!(TEMPLATE.contains(s));
        }
        assert!(INSTALLER.contains(LABEL));
        assert!(INSTALLER.contains(Path::new(MARKER).file_name().unwrap().to_str().unwrap()));
    }
}

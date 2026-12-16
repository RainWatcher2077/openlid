//! Modified in the RainWatcher2077 fork for a separate, locally pinned helper.
//! openlid-helper — the privileged daemon.
//!
//! Loaded by launchd as root. Listens for NSXPC connections from the
//! menubar app, validates them by code requirement, toggles
//! `pmset -a disablesleep` on request, and self-exits after 15 s of
//! inactivity.

#[cfg(not(feature = "local-daemon"))]
mod client_validator;
mod idle_exit;
#[cfg(feature = "local-daemon")]
mod local_daemon;
mod ownership_marker;
mod pmset;
mod xpc_listener;

use anyhow::Result;
use std::os::unix::io::AsRawFd;
use std::sync::Arc;

#[cfg(not(feature = "local-daemon"))]
use pmset::Pmset;
#[cfg(feature = "local-daemon")]
const HELPER_MACH_SERVICE_NAME: &str = "io.github.rainwatcher2077.openlid.helper";

#[cfg(not(feature = "local-daemon"))]
const HELPER_MACH_SERVICE_NAME: &str = "io.openlid.helper";

// ─────────────────────────────────────────────────────────────────────────────
// Code-requirement string: who is allowed to send XPC requests to the helper.
//
// The helper validates every incoming connection's signing identity against
// this string (via SecRequirementCreateWithString + SecCodeCheckValidity).
// A mismatch causes the connection to be rejected silently.
//
// At build time, set OPEN_LID_HELPER_PROFILE=dev (the build-app-bundle.sh
// default for ad-hoc-signed local development builds) or
// OPEN_LID_HELPER_PROFILE=prod (the release-workflow default for signed
// builds). Unset defaults to prod — fail-safe: a misconfigured build is
// strict, not permissive.
// ─────────────────────────────────────────────────────────────────────────────

/// DEV — permissive. Only requires that the caller claim bundle identifier
/// `io.openlid.app`. Ad-hoc-signed local builds satisfy this. NEVER ship a
/// distributed build with DEV active — any locally compiled "io.openlid.app"
/// could control your root daemon.
#[cfg(not(feature = "local-daemon"))]
const DEV_REQUIREMENT: &str = r#"identifier "io.openlid.app""#;

/// PROD — pins to bundle id + Apple-issued Developer ID Application cert
/// chain + the project's Team ID (`X5SZL4562S`).
///
/// The certificate field OIDs are Apple-assigned:
///   • `1.2.840.113635.100.6.2.6`  — "Developer ID" intermediate CA
///   • `1.2.840.113635.100.6.1.13` — "Developer ID Application" leaf cert
///
/// Together they mean: "the binary must be signed by a Developer ID
/// Application certificate issued under Apple's Developer ID CA to this team."
#[cfg(not(feature = "local-daemon"))]
const PROD_REQUIREMENT: &str = r#"identifier "io.openlid.app" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "X5SZL4562S""#;

/// Selects DEV vs PROD requirement at build time. `OPEN_LID_HELPER_PROFILE`
/// is read by `build.rs` and turned into a `cfg(helper_profile_dev)` flag
/// the helper checks here.
#[cfg(not(feature = "local-daemon"))]
fn active_requirement() -> &'static str {
    if cfg!(helper_profile_dev) {
        DEV_REQUIREMENT
    } else {
        PROD_REQUIREMENT
    }
}

fn main() -> Result<()> {
    guard_launched_by_launchd()?;
    setup_logging()?;
    tracing::info!("openlid-helper starting (pid {})", std::process::id());

    let pmset = Arc::new(pmset::RealPmset);
    let marker = Arc::new(ownership_marker::OwnershipMarker::new());
    #[cfg(feature = "local-daemon")]
    let validator = {
        // A failed restore leaves the marker intact. launchd retries a
        // non-zero exit before any client can claim the previous session.
        local_daemon::restore(pmset.as_ref(), &marker)?;
        Arc::new(local_daemon::ClientValidator::parse(
            &std::env::args().skip(1).collect::<Vec<_>>(),
        )?)
    };
    #[cfg(not(feature = "local-daemon"))]
    let validator = {
        if marker.exists() {
            pmset.set_disable_sleep(false)?;
            marker.remove()?;
        }
        Arc::new(client_validator::ClientValidator::new(active_requirement()))
    };

    let helper = xpc_listener::HelperImpl {
        pmset,
        marker,
        idle_exit: idle_exit::IdleExit::new(),
        validator,
    };

    xpc_listener::run_listener(helper, HELPER_MACH_SERVICE_NAME)?;
    Ok(())
}

#[cfg(not(feature = "local-daemon"))]
fn setup_logging() -> Result<()> {
    use tracing_subscriber::EnvFilter;

    let log_dir = std::path::Path::new("/Library/Logs/openlid");
    std::fs::create_dir_all(log_dir).ok();
    let file = tracing_appender::rolling::daily(log_dir, "helper.log");
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("OPEN_LID_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(file)
        .with_ansi(false)
        .init();
    Ok(())
}

#[cfg(feature = "local-daemon")]
fn setup_logging() -> Result<()> {
    // Never create or follow a log path supplied by an unprivileged user.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    Ok(())
}

fn guard_launched_by_launchd() -> Result<()> {
    #[cfg(feature = "local-daemon")]
    // SAFETY: geteuid takes no arguments and has no preconditions.
    anyhow::ensure!(unsafe { libc::geteuid() } == 0, "expected a system daemon");
    // SAFETY: getppid and isatty only inspect process state and the stdin descriptor.
    let ppid = unsafe { libc::getppid() };
    let stdin_is_tty = unsafe { libc::isatty(std::io::stdin().as_raw_fd()) } == 1;
    if ppid != 1 || stdin_is_tty {
        anyhow::bail!("openlid-helper must be loaded by launchd, not invoked directly");
    }
    Ok(())
}

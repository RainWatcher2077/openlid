//! RainWatcher2077 local helper. The installer pins an account and one signed
//! app build in the root-owned launchd plist. No client supplies commands,
//! paths or code requirements over XPC.
use crate::{ownership_marker::OwnershipMarker, pmset::Pmset};
use anyhow::{ensure, Context, Result};

pub struct ClientValidator {
    uid: libc::uid_t,
    pub requirement: String,
}

impl ClientValidator {
    pub fn parse(args: &[String]) -> Result<Self> {
        let [uid, hash] = args else {
            anyhow::bail!("expected a user ID and app CDHash");
        };
        ensure!(uid.bytes().all(|b| b.is_ascii_digit()), "invalid user ID");
        let uid = uid.parse::<libc::uid_t>()?;
        ensure!(uid > 0 && uid != libc::uid_t::MAX, "invalid user ID");
        ensure!(
            hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid app CDHash"
        );
        Ok(Self {
            uid,
            requirement: format!(
                r#"identifier "io.github.rainwatcher2077.openlid" and cdhash H"{hash}""#
            ),
        })
    }

    pub fn allows_uid(&self, uid: libc::uid_t) -> bool {
        self.uid == uid
    }
}

#[derive(Debug)]
pub struct RecoveryFailed;

impl std::fmt::Display for RecoveryFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not restore system sleep")
    }
}

/// Never clear a third party's setting on OFF, disconnect or startup. If the
/// system cannot confirm recovery, leave the marker in place for launchd.
pub fn restore(pmset: &dyn Pmset, marker: &OwnershipMarker) -> Result<()> {
    if !marker.owned()? {
        return Ok(());
    }
    if !matches!(pmset.read_disable_sleep(), Ok(false)) {
        pmset.set_disable_sleep(false)?;
        ensure!(!pmset.read_disable_sleep()?, "sleep is still disabled");
    }
    marker.remove()
}

/// Invoked only while holding the exclusive client's transaction lock.
pub fn set(pmset: &dyn Pmset, marker: &OwnershipMarker, enabled: bool) -> Result<()> {
    if !enabled {
        return restore(pmset, marker).context(RecoveryFailed);
    }
    let owned = marker.owned()?;
    if pmset.read_disable_sleep()? {
        ensure!(owned, "Sleep already disabled externally");
        return Ok(());
    }
    if !owned {
        marker.write()?;
    }
    let result = pmset.set_disable_sleep(true).and_then(|()| {
        ensure!(
            pmset.read_disable_sleep()?,
            "sleep prevention did not take effect"
        );
        Ok(())
    });
    if let Err(e) = result {
        // pmset can fail after applying a change. Undo it before reporting
        // failure, even if the caller already disconnected.
        restore(pmset, marker).context(RecoveryFailed)?;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmset::tests::FakePmset;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn local_identity_pins_a_user_and_a_single_build() {
        let v = ClientValidator::parse(&["501".into(), HASH.into()]).unwrap();
        assert!(v.allows_uid(501));
        assert!(!v.allows_uid(502));
        assert!(!v.allows_uid(0));
        assert_eq!(
            v.requirement,
            format!(r#"identifier "io.github.rainwatcher2077.openlid" and cdhash H"{HASH}""#)
        );
        assert!(ClientValidator::parse(&[]).is_err());
        assert!(ClientValidator::parse(&["501".into(), HASH.into(), "more".into()]).is_err());
        for uid in ["", "+501", "0", "-1", "4294967295", "1 "] {
            assert!(ClientValidator::parse(&[uid.into(), HASH.into()]).is_err());
        }
        for hash in [
            "",
            "ab",
            "0123456789abcdef0123456789abcdef0123456X",
            "0\" or true",
        ] {
            assert!(ClientValidator::parse(&["501".into(), hash.into()]).is_err());
        }
    }

    #[test]
    fn security_framework_accepts_the_pinned_requirement() {
        use core_foundation::{base::TCFType, string::CFString};
        use security_framework_sys::code_signing::SecRequirementCreateWithString;

        let v = ClientValidator::parse(&["501".into(), HASH.into()]).unwrap();
        let requirement = CFString::new(&v.requirement);
        let mut parsed = std::ptr::null_mut();
        // SAFETY: the input CFString outlives this call and the output is
        // a writable pointer to an owned SecRequirementRef.
        let status = unsafe {
            SecRequirementCreateWithString(requirement.as_concrete_TypeRef(), 0, &mut parsed)
        };
        assert_eq!(status, 0);
        assert!(!parsed.is_null());
        // SAFETY: the Create rule above returned a retained reference.
        unsafe { core_foundation_sys::base::CFRelease(parsed.cast()) };
    }

    #[test]
    fn failed_preflight_cannot_disable_sleep_or_create_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = OwnershipMarker::at(&dir.path().join("active"));
        let p = FakePmset::new();
        p.fail_read.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(set(&p, &marker, true).is_err());
        assert!(p.set_calls.lock().unwrap().is_empty());
        assert!(!marker.owned().unwrap());
    }

    #[test]
    fn never_adopt_or_clear_an_external_setting() {
        let dir = tempfile::tempdir().unwrap();
        let marker = OwnershipMarker::at(&dir.path().join("active"));
        let p = FakePmset::new();
        *p.enabled.lock().unwrap() = true;
        assert!(set(&p, &marker, true).is_err());
        set(&p, &marker, false).unwrap();
        restore(&p, &marker).unwrap();
        assert!(p.set_calls.lock().unwrap().is_empty());
        assert!(!marker.owned().unwrap());
    }

    #[test]
    fn startup_recovers_only_our_own_setting_and_preserves_failed_recovery() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let marker = OwnershipMarker::at(&dir.path().join("active"));
        let p = FakePmset::new();
        set(&p, &marker, true).unwrap();
        set(&p, &marker, true).unwrap();
        p.fail_set.store(true, Ordering::SeqCst);
        assert!(restore(&p, &marker).is_err());
        assert!(marker.owned().unwrap());
        p.fail_set.store(false, Ordering::SeqCst);
        restore(&p, &marker).unwrap();
        assert!(!marker.owned().unwrap());
        assert_eq!(*p.set_calls.lock().unwrap(), [true, false]);
    }

    #[test]
    fn a_failed_enable_that_changed_pmset_is_rolled_back() {
        struct PartialFailure(FakePmset);
        impl Pmset for PartialFailure {
            fn set_disable_sleep(&self, enable: bool) -> Result<()> {
                self.0.set_disable_sleep(enable)?;
                ensure!(!enable, "write took effect despite failure");
                Ok(())
            }
            fn read_disable_sleep(&self) -> Result<bool> {
                self.0.read_disable_sleep()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = OwnershipMarker::at(&dir.path().join("active"));
        let p = PartialFailure(FakePmset::new());
        assert!(set(&p, &marker, true).is_err());
        assert!(!marker.owned().unwrap());
        assert_eq!(*p.0.set_calls.lock().unwrap(), [true, false]);
    }
}

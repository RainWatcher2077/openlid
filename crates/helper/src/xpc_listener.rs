//! Modified in the RainWatcher2077 fork to serialize local power requests
//! with disconnect cleanup. The local daemon accepts only its installed
//! user and signed app build through Foundation's listener requirement.
//! The original service keeps its own signing policy and multiple clients.

use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::{Block, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
#[cfg(not(feature = "local-daemon"))]
use objc2::sel;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{
    NSObject, NSRunLoop, NSString, NSXPCConnection, NSXPCInterface, NSXPCListener,
    NSXPCListenerDelegate,
};

#[cfg(not(feature = "local-daemon"))]
use crate::client_validator::ClientValidator;
use crate::idle_exit::IdleExit;
#[cfg(feature = "local-daemon")]
use crate::local_daemon::ClientValidator;
use crate::ownership_marker::OwnershipMarker;
use crate::pmset::Pmset;

/// Type-erased view of the three operations the listener needs to call.
/// Lets us hide the `P: Pmset` generic from the Obj-C class boundary.
trait HelperHandle: Send + Sync {
    fn handle_set_sleep_prevention(&self, enabled: bool) -> anyhow::Result<()>;
    fn handle_get_status(&self) -> anyhow::Result<bool>;
    fn validator(&self) -> &ClientValidator;
    fn idle_exit(&self) -> &IdleExit;
}

/// Concrete helper state. Generic over the [`Pmset`] implementation so tests
/// can substitute a fake.
pub struct HelperImpl<P: Pmset + 'static> {
    pub pmset: Arc<P>,
    pub marker: Arc<OwnershipMarker>,
    pub idle_exit: IdleExit,
    pub validator: Arc<ClientValidator>,
}

impl<P: Pmset + 'static> HelperImpl<P> {
    #[cfg(feature = "local-daemon")]
    pub fn handle_set_sleep_prevention(&self, enabled: bool) -> anyhow::Result<()> {
        crate::local_daemon::set(self.pmset.as_ref(), &self.marker, enabled)
    }

    #[cfg(not(feature = "local-daemon"))]
    /// Apply a sleep-prevention change. The order matters for crash recovery:
    /// on `enabled=true`, write the marker FIRST; on `enabled=false`, remove
    /// the marker LAST. That way, the marker is present iff the system is in
    /// the "sleep-disabled" state, which is what the startup recovery logic
    /// in `main.rs` checks.
    pub fn handle_set_sleep_prevention(&self, enabled: bool) -> anyhow::Result<()> {
        if enabled {
            self.marker.write()?;
            self.pmset.set_disable_sleep(true)?;
        } else {
            self.pmset.set_disable_sleep(false)?;
            self.marker.remove()?;
        }
        Ok(())
    }

    /// Returns true when sleep is currently disabled by `pmset -a disablesleep 1`.
    pub fn handle_get_status(&self) -> anyhow::Result<bool> {
        self.pmset.read_disable_sleep()
    }
}

impl<P: Pmset + 'static> HelperHandle for HelperImpl<P> {
    fn handle_set_sleep_prevention(&self, enabled: bool) -> anyhow::Result<()> {
        HelperImpl::handle_set_sleep_prevention(self, enabled)
    }
    fn handle_get_status(&self) -> anyhow::Result<bool> {
        HelperImpl::handle_get_status(self)
    }
    fn validator(&self) -> &ClientValidator {
        &self.validator
    }
    fn idle_exit(&self) -> &IdleExit {
        &self.idle_exit
    }
}

#[derive(Clone)]
struct Shared {
    helper: Arc<dyn HelperHandle>,
    active_connections: Arc<Mutex<usize>>,
}

impl Shared {
    fn new(helper: Arc<dyn HelperHandle>) -> Self {
        Self {
            helper,
            active_connections: Arc::new(Mutex::new(0)),
        }
    }

    fn arm_idle_exit(&self) {
        let active = Arc::clone(&self.active_connections);
        self.helper.idle_exit().arm(move || {
            // A connection can arrive after the timer checked its generation.
            // Hold the admission lock through exit to close this race.
            let count = active.lock().unwrap();
            if *count == 0 {
                std::process::exit(0);
            }
        });
    }
}

fn on_connection_opened(shared: &Shared) -> bool {
    let mut count = shared.active_connections.lock().unwrap();
    if cfg!(feature = "local-daemon") && *count != 0 {
        return false;
    }
    if *count == 0 {
        shared.helper.idle_exit().disarm();
    }
    *count += 1;
    true
}

fn on_connection_closed(shared: &Shared) {
    let mut count = shared.active_connections.lock().unwrap();
    *count -= 1;
    if *count == 0 {
        shared.arm_idle_exit();
    }
}

/// Both XPC interruption and invalidation can fire for the same connection.
/// Serialize them against requests and reject late messages from that client,
/// even if a new client has already acquired the service.
struct Connection {
    shared: Shared,
    closed: Mutex<bool>,
}

impl Connection {
    fn open(shared: &Shared) -> Option<Arc<Self>> {
        on_connection_opened(shared).then(|| {
            Arc::new(Self {
                shared: shared.clone(),
                closed: Mutex::new(false),
            })
        })
    }

    fn set(&self, enabled: bool) -> anyhow::Result<()> {
        let closed = self.closed.lock().unwrap();
        anyhow::ensure!(!*closed, "closed connection");
        self.shared.helper.handle_set_sleep_prevention(enabled)
    }

    fn status(&self) -> anyhow::Result<bool> {
        let closed = self.closed.lock().unwrap();
        anyhow::ensure!(!*closed, "closed connection");
        self.shared.helper.handle_get_status()
    }

    fn close(&self) {
        let mut closed = self.closed.lock().unwrap();
        if *closed {
            return;
        }
        *closed = true;
        #[cfg(feature = "local-daemon")]
        if let Err(e) = self.shared.helper.handle_set_sleep_prevention(false) {
            // Keep the marker and ask launchd to retry via startup recovery.
            tracing::error!("sleep recovery after disconnect failed: {e:#}");
            std::process::exit(1);
        }
        on_connection_closed(&self.shared);
    }
}

// Retain upstream's audit token check for the original service only.
// The local helper uses the public macOS 13 signing policy on the listener.
#[cfg(not(feature = "local-daemon"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct AuditTokenT([u32; 8]);

// SAFETY: AuditTokenT is a plain 32-byte POD value with the same layout as
// Apple's `audit_token_t`, declared as `struct audit_token { unsigned int val[8]; }`.
// We use the matching encoding `{?=[8I]}` so objc2's debug-build signature
// verification accepts it.
#[cfg(not(feature = "local-daemon"))]
unsafe impl objc2::encode::Encode for AuditTokenT {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct(
        "?",
        &[objc2::encode::Encoding::Array(
            8,
            &<u32 as objc2::encode::Encode>::ENCODING,
        )],
    );
}

#[cfg(not(feature = "local-daemon"))]
fn extract_audit_token(conn: &NSXPCConnection) -> Option<[u8; 32]> {
    let sel_audit_token = sel!(auditToken);
    // SAFETY: NSObject respondsToSelector: takes a selector and returns BOOL.
    let responds: bool = unsafe { msg_send![conn, respondsToSelector: sel_audit_token] };
    if !responds {
        tracing::warn!("NSXPCConnection does not expose auditToken; cannot validate caller");
        return None;
    }
    // SAFETY: the checked upstream selector takes no arguments and returns a
    // 32-byte `audit_token_t`. The `AuditTokenT` repr matches.
    let token: AuditTokenT = unsafe { msg_send![conn, auditToken] };
    // SAFETY: AuditTokenT is `#[repr(C)]` of `[u32; 8]`, layout-compatible
    // with `[u8; 32]`.
    let bytes: [u8; 32] = unsafe { std::mem::transmute(token) };
    Some(bytes)
}

define_class!(
    /// Object exported on each accepted XPC connection. Implements the three
    /// methods of `OpenLidHelperProtocol` by delegating into the type-erased
    /// `HelperHandle` stored in its ivar.
    #[unsafe(super(NSObject))]
    #[name = "OpenLidHelperExported"]
    #[ivars = Arc<Connection>]
    struct Exported;

    impl Exported {
        // setSleepPreventionEnabled:withReply:
        //
        // Reply block signature is `void(^)(BOOL ok, NSString * _Nullable error)`,
        // which Clang emits as `v20@?0B8@"NSString"12`. We don't need to set
        // that encoding ourselves — we are the *callee* receiving a block
        // proxy that NSXPC built on the other side. We only need to invoke
        // it correctly.
        //
        // The NSString* error parameter is nullable, so we use `*mut NSString`
        // and pass null on success.
        #[unsafe(method(setSleepPreventionEnabled:withReply:))]
        fn set_sleep_prevention(
            &self,
            enabled: Bool,
            reply: NonNull<Block<dyn Fn(Bool, *mut NSString)>>,
        ) {
            match self.ivars().set(enabled.as_bool()) {
                Ok(()) => {
                    tracing::info!("set_sleep_prevention enabled={} ok", enabled.as_bool());
                    // SAFETY: reply block is provided by NSXPC on the receiving
                    // side; it expects exactly the encoded signature. Calling
                    // with (BOOL, NSString*) where the second is null on
                    // success matches the protocol declaration.
                    unsafe {
                        reply.as_ref().call((Bool::YES, std::ptr::null_mut()));
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("set_sleep_prevention failed: {msg}");
                    #[cfg(feature = "local-daemon")]
                    if e.is::<crate::local_daemon::RecoveryFailed>() {
                        // launchd restarts the helper with the marker intact.
                        std::process::exit(1);
                    }
                    let ns_err = NSString::from_str(&msg);
                    // SAFETY: see above. We pass a retained NSString pointer;
                    // NSXPC retains/copies as needed before serializing.
                    unsafe {
                        reply
                            .as_ref()
                            .call((Bool::NO, Retained::as_ptr(&ns_err) as *mut NSString));
                    }
                }
            }
        }

        // getSleepPreventionStatusWithReply:
        //
        // Reply block signature is `void(^)(BOOL ok, BOOL active, NSString * _Nullable error)`,
        // which Clang emits as `v24@?0B8B12@"NSString"16`. Same comment as
        // above re: encoding string.
        #[unsafe(method(getSleepPreventionStatusWithReply:))]
        fn get_status(
            &self,
            reply: NonNull<Block<dyn Fn(Bool, Bool, *mut NSString)>>,
        ) {
            match self.ivars().status() {
                Ok(active) => {
                    tracing::info!("get_status active={active}");
                    // SAFETY: reply block matches protocol declaration.
                    unsafe {
                        reply.as_ref().call((Bool::YES, Bool::new(active), std::ptr::null_mut()));
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("get_status failed: {msg}");
                    let ns_err = NSString::from_str(&msg);
                    // SAFETY: see above.
                    unsafe {
                        reply.as_ref().call((
                            Bool::NO,
                            Bool::NO,
                            Retained::as_ptr(&ns_err) as *mut NSString,
                        ));
                    }
                }
            }
        }

        // pingWithReply:
        //
        // Reply block signature is `void(^)(void)`, which Clang emits as
        // `v8@?0`. We just call it with no arguments.
        #[unsafe(method(pingWithReply:))]
        fn ping(&self, reply: NonNull<Block<dyn Fn()>>) {
            // SAFETY: reply block matches protocol declaration.
            unsafe {
                reply.as_ref().call(());
            }
        }
    }

    unsafe impl NSObjectProtocol for Exported {}
);

impl Exported {
    fn new(shared: Arc<Connection>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: NSObject's init returns Self.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    /// NSXPCListenerDelegate. On `shouldAcceptNewConnection`, validates the
    /// caller via SecCode, sets the connection's exported interface and
    /// object, and wires invalidation/interruption handlers that drive the
    /// idle-exit timer.
    #[unsafe(super(NSObject))]
    #[name = "OpenLidHelperListenerDelegate"]
    #[ivars = Shared]
    struct ListenerDelegate;

    impl ListenerDelegate {}

    unsafe impl NSObjectProtocol for ListenerDelegate {}

    unsafe impl NSXPCListenerDelegate for ListenerDelegate {
        // The Obj-C signature is `-(BOOL)listener:shouldAcceptNewConnection:`
        // and `define_class!` rewrites the body so a `bool` becomes a `Bool`
        // at the ABI boundary. We use `Bool` directly here so explicit
        // `return Bool::NO;` paths work cleanly.
        #[unsafe(method(listener:shouldAcceptNewConnection:))]
        fn listener_should_accept_new_connection(
            &self,
            _listener: &NSXPCListener,
            new_connection: &NSXPCConnection,
        ) -> Bool {
            let shared = self.ivars();

            #[cfg(feature = "local-daemon")]
            if !shared.helper.validator().allows_uid(new_connection.effectiveUserIdentifier()) {
                tracing::warn!("rejecting connection: wrong account");
                return Bool::NO;
            }

            #[cfg(not(feature = "local-daemon"))]
            {
                let Some(token) = extract_audit_token(new_connection) else {
                    tracing::warn!("rejecting connection: could not extract audit token");
                    return Bool::NO;
                };
                if !shared.helper.validator().allows(token) {
                    tracing::warn!("rejecting connection: client failed code requirement");
                    return Bool::NO;
                }
            }
            let Some(connection) = Connection::open(shared) else {
                tracing::warn!("rejecting second control connection");
                return Bool::NO;
            };

            // Configure the connection with our protocol and exported object.
            // SAFETY: `protocol()` returns a Clang-emitted Protocol that
            // matches the methods on `Exported` declared above.
            let interface = unsafe {
                NSXPCInterface::interfaceWithProtocol(openlid_helper_protocol::protocol())
            };
            new_connection.setExportedInterface(Some(&interface));

            let exported = Exported::new(connection.clone());
            // SAFETY: `exported` conforms to OpenLidHelperProtocol via define_class!.
            unsafe {
                new_connection.setExportedObject(Some(&*exported));
            }

            // Wire connection lifecycle handlers. These blocks are invoked
            // by NSXPC when the connection invalidates or interrupts; they
            // are NOT reply blocks, so RcBlock::new (without an encoding) is
            // sufficient — NSXPC does not introspect them.
            let invalidated = connection.clone();
            let invalidation = RcBlock::new(move || invalidated.close());
            new_connection.setInvalidationHandler(Some(&invalidation));
            let interruption = RcBlock::new(move || connection.close());
            new_connection.setInterruptionHandler(Some(&interruption));

            new_connection.resume();
            Bool::YES
        }
    }
);

impl ListenerDelegate {
    fn new(shared: Shared) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: NSObject's init returns Self.
        unsafe { msg_send![super(this), init] }
    }
}

/// Block forever running an NSXPC listener for `mach_service_name`. The
/// process will exit (via `std::process::exit(0)`) when the idle-exit timer
/// fires after `IDLE_EXIT_SECS` of zero active connections.
pub fn run_listener<P: Pmset + Send + Sync + 'static>(
    helper: HelperImpl<P>,
    mach_service_name: &str,
) -> anyhow::Result<()> {
    let service_name = NSString::from_str(mach_service_name);
    let listener = NSXPCListener::initWithMachServiceName(NSXPCListener::alloc(), &service_name);
    #[cfg(feature = "local-daemon")]
    listener
        .setConnectionCodeSigningRequirement(&NSString::from_str(&helper.validator.requirement));
    let shared = Shared::new(Arc::new(helper));
    shared.arm_idle_exit();
    let delegate = ListenerDelegate::new(shared);
    let delegate_proto: &ProtocolObject<dyn NSXPCListenerDelegate> =
        ProtocolObject::from_ref(&*delegate);
    listener.setDelegate(Some(delegate_proto));

    // setDelegate stores a weak reference. Leak the Retained so the delegate
    // outlives the run loop (which runs forever; the OS reclaims everything
    // when the process exits).
    let _delegate_leak = Box::leak(Box::new(delegate));

    listener.resume();
    tracing::info!("NSXPC listener resumed on Mach service {mach_service_name}; entering run loop");

    // Block forever. The only exit path is `std::process::exit(0)` from the
    // idle-exit timer, or a fatal signal from launchd.
    let run_loop = NSRunLoop::currentRunLoop();
    run_loop.run();

    // run_loop.run() never returns under normal operation. If it ever does,
    // surface that as an error so launchd can observe a non-zero exit.
    Err(anyhow::anyhow!("NSRunLoop returned unexpectedly"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmset::tests::FakePmset;
    use std::sync::atomic::Ordering;
    use tempfile::tempdir;

    fn make_impl(marker_path: std::path::PathBuf) -> HelperImpl<FakePmset> {
        HelperImpl {
            pmset: Arc::new(FakePmset::new()),
            marker: Arc::new(OwnershipMarker::at(&marker_path)),
            idle_exit: IdleExit::new(),
            #[cfg(feature = "local-daemon")]
            validator: Arc::new(ClientValidator::parse(&["501".into(), "ab".repeat(20)]).unwrap()),
            #[cfg(not(feature = "local-daemon"))]
            validator: Arc::new(ClientValidator::new(r#"identifier "io.openlid.app""#)),
        }
    }

    #[test]
    fn set_sleep_prevention_true_writes_marker_then_disables_sleep() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("marker.flag");
        let helper = make_impl(marker.clone());

        helper.handle_set_sleep_prevention(true).unwrap();

        assert!(
            marker.exists(),
            "marker should be written before pmset toggle"
        );
        assert!(
            *helper.pmset.enabled.lock().unwrap(),
            "pmset should be set to disablesleep=1"
        );
        assert_eq!(*helper.pmset.set_calls.lock().unwrap(), vec![true]);
    }

    #[test]
    fn set_sleep_prevention_false_reenables_sleep_then_removes_marker() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("marker.flag");
        let helper = make_impl(marker.clone());

        // First arm it, so the marker exists and pmset has been toggled.
        helper.handle_set_sleep_prevention(true).unwrap();
        assert!(marker.exists());

        helper.handle_set_sleep_prevention(false).unwrap();

        assert!(
            !marker.exists(),
            "marker should be removed after re-enabling sleep"
        );
        assert!(!*helper.pmset.enabled.lock().unwrap());
        assert_eq!(*helper.pmset.set_calls.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn get_status_reflects_pmset_state() {
        let dir = tempdir().unwrap();
        let helper = make_impl(dir.path().join("marker.flag"));

        assert!(!helper.handle_get_status().unwrap());
        helper.handle_set_sleep_prevention(true).unwrap();
        assert!(helper.handle_get_status().unwrap());
    }

    // ─────────────────────────────────────────────────────────────────────
    // Failure paths. These tests *codify* the contracts on partial
    // failure of handle_set_sleep_prevention: the marker tracks "we
    // attempted to flip pmset", and it stays on disk until a *successful*
    // re-enable. Removing the marker after a failed pmset call would lie
    // about the system's sleep state.
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    #[cfg(not(feature = "local-daemon"))]
    fn set_true_returns_err_when_pmset_fails_and_keeps_marker() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("marker.flag");
        let helper = make_impl(marker.clone());
        helper.pmset.fail_set.store(true, Ordering::SeqCst);

        let err = helper.handle_set_sleep_prevention(true).unwrap_err();
        assert!(
            format!("{err:#}").contains("pmset set_disable_sleep failure"),
            "unexpected error: {err:#}",
        );

        // CONTRACT: marker was written before the pmset attempt, and it
        // stays on disk.
        assert!(marker.exists(), "marker must remain after partial failure");
        // FakePmset does not record failed calls.
        assert!(helper.pmset.set_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn set_false_returns_err_when_pmset_fails_and_keeps_marker() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("marker.flag");
        let helper = make_impl(marker.clone());

        // Enable cleanly so marker exists and pmset reports disabled-sleep.
        helper.handle_set_sleep_prevention(true).unwrap();
        assert!(marker.exists());
        assert!(*helper.pmset.enabled.lock().unwrap());

        // Now make the disable-pmset call fail.
        helper.pmset.fail_set.store(true, Ordering::SeqCst);
        let err = helper.handle_set_sleep_prevention(false).unwrap_err();
        assert!(format!("{err:#}").contains("pmset set_disable_sleep failure"));

        // CONTRACT: marker must NOT be removed if we failed to re-enable
        // sleep. The marker existing means pmset is still in the disabled
        // state; removing it now would lie.
        assert!(marker.exists(), "marker must remain when re-enable fails");
        assert!(
            *helper.pmset.enabled.lock().unwrap(),
            "pmset state should still report disabled-sleep",
        );
    }

    #[test]
    fn set_true_returns_err_when_marker_write_fails_and_pmset_not_called() {
        let dir = tempdir().unwrap();
        // Plant a regular file where the marker's parent directory should
        // be — `create_dir_all` inside OwnershipMarker::write will fail
        // because the parent path is a file, not a directory.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"").unwrap();
        let marker = blocker.join("marker.flag");
        let helper = make_impl(marker.clone());

        let _ = helper
            .handle_set_sleep_prevention(true)
            .expect_err("marker.write should fail when parent is a regular file");

        // CONTRACT: pmset must NOT be called if the marker write failed.
        // The marker write is the "claim ownership" step.
        assert!(helper.pmset.set_calls.lock().unwrap().is_empty());
        assert!(!*helper.pmset.enabled.lock().unwrap());
    }

    // ─────────────────────────────────────────────────────────────────────
    // Connection counter — drives idle_exit arm/disarm
    // ─────────────────────────────────────────────────────────────────────

    fn make_shared(marker_path: std::path::PathBuf) -> (Arc<dyn HelperHandle>, Shared) {
        let helper = make_impl(marker_path);
        let helper_handle: Arc<dyn HelperHandle> = Arc::new(helper);
        let shared = Shared::new(Arc::clone(&helper_handle));
        (helper_handle, shared)
    }

    #[test]
    #[cfg(feature = "local-daemon")]
    fn exclusive_disconnect_releases_and_stale_callbacks_are_harmless() {
        let dir = tempdir().unwrap();
        let (helper, shared) = make_shared(dir.path().join("marker.flag"));
        let first = Connection::open(&shared).unwrap();
        assert!(Connection::open(&shared).is_none());
        first.set(true).unwrap();
        assert!(first.status().unwrap());
        first.close();
        assert!(!helper.handle_get_status().unwrap());
        let next = Connection::open(&shared).unwrap();
        next.set(true).unwrap();
        first.close();
        assert!(first.set(false).is_err());
        assert!(first.status().is_err());
        assert!(next.status().unwrap());
        next.close();
        helper.idle_exit().disarm();
        assert!(!helper.handle_get_status().unwrap());
    }

    #[test]
    fn open_from_zero_disarms_idle_exit() {
        let dir = tempdir().unwrap();
        let (helper, shared) = make_shared(dir.path().join("marker.flag"));

        // Pre-arm so the disarm is observable. The 15-s exit closure
        // wouldn't fire before the test ends; on_connection_opened disarms
        // it before that anyway.
        helper.idle_exit().arm(|| {});
        assert!(helper.idle_exit().is_armed());

        on_connection_opened(&shared);

        assert_eq!(*shared.active_connections.lock().unwrap(), 1);
        assert!(
            !helper.idle_exit().is_armed(),
            "first connection should disarm idle_exit",
        );
    }

    #[test]
    #[cfg(not(feature = "local-daemon"))]
    fn open_while_active_does_not_touch_idle_exit() {
        let dir = tempdir().unwrap();
        let (helper, shared) = make_shared(dir.path().join("marker.flag"));
        // Simulate one already-open connection.
        *shared.active_connections.lock().unwrap() = 1;
        assert!(!helper.idle_exit().is_armed());

        on_connection_opened(&shared);

        assert_eq!(*shared.active_connections.lock().unwrap(), 2);
        assert!(
            !helper.idle_exit().is_armed(),
            "subsequent connections must not change idle_exit state",
        );
    }

    #[test]
    fn close_to_zero_arms_idle_exit() {
        let dir = tempdir().unwrap();
        let (helper, shared) = make_shared(dir.path().join("marker.flag"));
        *shared.active_connections.lock().unwrap() = 1;
        assert!(!helper.idle_exit().is_armed());

        on_connection_closed(&shared);

        assert_eq!(*shared.active_connections.lock().unwrap(), 0);
        assert!(
            helper.idle_exit().is_armed(),
            "last close should arm idle_exit",
        );
        // Disarm so the 15-s exit timer (which would call
        // std::process::exit(0)) doesn't fire mid-test-suite.
        helper.idle_exit().disarm();
    }

    #[test]
    fn close_while_still_active_does_not_arm() {
        let dir = tempdir().unwrap();
        let (helper, shared) = make_shared(dir.path().join("marker.flag"));
        *shared.active_connections.lock().unwrap() = 2;
        assert!(!helper.idle_exit().is_armed());

        on_connection_closed(&shared);

        assert_eq!(*shared.active_connections.lock().unwrap(), 1);
        assert!(
            !helper.idle_exit().is_armed(),
            "must not arm while still active",
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // HelperHandle trait dispatch — exercises the forwarding impl that
    // sits between the NSXPC-facing `Exported` class and the concrete
    // `HelperImpl`. The other tests in this module call methods on
    // `HelperImpl` directly, which leaves the trait impl untested; if
    // those forwarding methods ever drift (different argument order,
    // wrong helper reference, etc.) every NSXPC client call would be
    // wrong but unit tests would still pass without these.
    // ─────────────────────────────────────────────────────────────────────

    fn make_impl_arc(marker_path: std::path::PathBuf) -> Arc<HelperImpl<FakePmset>> {
        Arc::new(make_impl(marker_path))
    }

    #[test]
    fn helper_handle_trait_forwards_set_sleep_prevention() {
        let dir = tempdir().unwrap();
        let marker = dir.path().join("marker.flag");
        let helper = make_impl_arc(marker.clone());
        let trait_obj: Arc<dyn HelperHandle> = helper.clone();

        trait_obj
            .handle_set_sleep_prevention(true)
            .expect("forwarded call should succeed");

        // State must be modified on the SAME underlying HelperImpl — the
        // trait impl must not silently route to a different instance.
        assert!(marker.exists());
        assert!(*helper.pmset.enabled.lock().unwrap());
    }

    #[test]
    fn helper_handle_trait_forwards_get_status() {
        let dir = tempdir().unwrap();
        let helper = make_impl_arc(dir.path().join("marker.flag"));
        let trait_obj: Arc<dyn HelperHandle> = helper.clone();

        assert!(!trait_obj.handle_get_status().unwrap());
        helper.handle_set_sleep_prevention(true).unwrap();
        // The trait dispatch must read through to the same pmset.
        assert!(trait_obj.handle_get_status().unwrap());
    }

    #[test]
    #[cfg(not(feature = "local-daemon"))]
    fn helper_handle_trait_returns_validator_that_rejects_bogus_token() {
        // The trait's `validator()` getter is consumed by
        // `ListenerDelegate::shouldAcceptNewConnection` to authorize
        // incoming peers. Pin the contract that it returns the helper's
        // own validator (configured with the production code requirement)
        // and that an all-zero token is rejected — the same baseline that
        // `client_validator::tests::validator_with_invalid_token_rejects`
        // pins for `ClientValidator` directly.
        let dir = tempdir().unwrap();
        let helper = make_impl_arc(dir.path().join("marker.flag"));
        let trait_obj: Arc<dyn HelperHandle> = helper;

        let bogus = [0u8; 32];
        assert!(!trait_obj.validator().allows(bogus));
    }
}

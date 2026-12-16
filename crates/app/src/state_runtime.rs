// Modified in the RainWatcher2077 fork for countdowns, localization and local builds.
//! Owns the live AppState. Subscribes to lid, power, and timer events;
//! re-evaluates `should_prevent_sleep` after each event; calls into the
//! PowerController to reconcile the helper with the desired state.

use anyhow::Result;
use chrono::{DateTime, Local};
use openlid_core::config::Config;
use openlid_core::ipc::control::Snapshot;
use openlid_core::mode::{LidState, PowerSource, Schedule};
use openlid_core::platform::{DisplayController, LidObserver, PowerController, PowerSourceMonitor};
use openlid_core::state::{
    in_transit_auto_disable_decision, should_prevent_sleep, AppState, InTransitAutoDisableDecision,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration as StdDuration;

/// How long to wait before re-evaluating an in-transit auto-disable that
/// was deferred because the machine was busy. Short relative to the
/// configured network timeout: by the time we defer, the network has
/// already been unreachable past the threshold, so all we're waiting on
/// is the machine going idle.
const IN_TRANSIT_BUSY_RECHECK_INTERVAL: StdDuration = StdDuration::from_secs(60);

/// Patch struct for updating preferences atomically. Each `Some(_)` replaces
/// the corresponding field; `None` leaves it untouched.
///
/// `schedule` uses an extra `Option` layer: outer `None` means "leave alone",
/// `Some(None)` means "clear", `Some(Some(s))` means "set to s". The
/// `set_preferences` apply path mirrors the value into
/// `state.modifiers.schedule` so `should_prevent_sleep` sees the gate without
/// an extra reload.
#[derive(Debug, Default, Clone)]
pub struct PrefsPatch {
    pub start_at_login: Option<bool>,
    pub activate_at_launch: Option<bool>,
    pub battery_threshold_pct: Option<Option<u8>>,
    pub prevent_display_sleep: Option<bool>,
    pub schedule: Option<Option<Schedule>>,
    /// In-transit auto-disable threshold (minutes). Three-state:
    /// outer `None` = leave alone, `Some(None)` = clear (feature off),
    /// `Some(Some(n))` = set to n.
    pub in_transit_timeout_minutes: Option<Option<u32>>,
}

/// Notification fired whenever any state-affecting field changes. Listeners
/// run on whichever thread triggered the change (menu click = main thread,
/// CLI = control-server worker thread, lid/power events = main thread via
/// IOKit run-loop sources). UI listeners MUST hop to main themselves before
/// touching AppKit.
pub type StateListener = Arc<dyn Fn(&Snapshot) + Send + Sync>;

/// Serialize decisions and their side effects, including the final release on
/// quit. A stale timer callback must never undo a newer menu or CLI action.
#[derive(Default)]
struct AppliedState {
    system: bool,
    display: bool,
    stopped: bool,
    error: Option<String>,
}

/// The preferences UI uses local times. Check the next edge even when neither
/// power nor lid state changes. The worker also rechecks the wall clock once
/// a minute during timed sessions to accommodate clock and time-zone changes.
fn next_check(s: &AppState, now: DateTime<Local>) -> Option<DateTime<Local>> {
    if !s.enabled {
        return None;
    }
    let mut next = s.until;
    if let Some(window) = &s.modifiers.schedule {
        for boundary in [window.start, window.end] {
            let mut delay = boundary - now.time();
            if delay <= chrono::Duration::zero() {
                delay += chrono::Duration::days(1);
            }
            let at = now + delay;
            next = Some(next.map_or(at, |expiry| expiry.min(at)));
        }
    }
    next
}

pub struct StateRuntime<P, L, S, D>
where
    P: PowerController + 'static,
    L: LidObserver + 'static,
    S: PowerSourceMonitor + 'static,
    D: DisplayController + 'static,
{
    pub state: Arc<Mutex<AppState>>,
    applied: Mutex<AppliedState>,
    timer: mpsc::Sender<Option<DateTime<Local>>>,
    config: Mutex<Config>,
    power: Arc<P>,
    display: Arc<D>,
    _lid: Arc<L>,
    _power_source: Arc<S>,
    config_path: PathBuf,
    listeners: Mutex<Vec<StateListener>>,
    /// Invalidate in-flight transit checks when reachability changes.
    in_transit_generation: AtomicU64,
    /// System-activity probe for the in-transit detector. Returns `true`
    /// when the machine is doing real work (a headless agent), in which
    /// case the auto-disable defers instead of sleeping the Mac. Defaults
    /// to "never busy" so tests and headless contexts behave
    /// deterministically; `menubar::run` swaps in the real load-average
    /// reader via `set_busy_probe`. Mirrors how the network monitor is
    /// wired externally rather than threaded through a generic.
    busy_probe: Mutex<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl<P, L, S, D> StateRuntime<P, L, S, D>
where
    P: PowerController + Send + Sync + 'static,
    L: LidObserver + Send + Sync + 'static,
    S: PowerSourceMonitor + Send + Sync + 'static,
    D: DisplayController + Send + Sync + 'static,
{
    pub fn new(
        power: Arc<P>,
        lid: Arc<L>,
        power_source: Arc<S>,
        display: Arc<D>,
        config_path: PathBuf,
    ) -> Result<Arc<Self>> {
        let cfg = Config::load(&config_path)?;

        // Decision 1: "Restore last state" by default. If `activate_at_launch`
        // is set, override with `enabled = true` regardless of persisted state.
        let enabled = if cfg.activate_at_launch {
            true
        } else {
            cfg.enabled
        };

        let state = AppState {
            enabled,
            modifiers: cfg.modifiers.clone(),
            until: None, // timers are transient — never persisted
            lid: lid.current(),
            power: power_source.current(),
            network_reachable: true, // optimistic; the monitor publishes the real value at startup
            network_unreachable_since: None,
        };

        let (timer, updates) = mpsc::channel();
        let rt = Arc::new(Self {
            state: Arc::new(Mutex::new(state)),
            applied: Mutex::new(AppliedState::default()),
            timer,
            config: Mutex::new(cfg),
            power,
            display,
            _lid: lid.clone(),
            _power_source: power_source.clone(),
            config_path,
            listeners: Mutex::new(Vec::new()),
            in_transit_generation: AtomicU64::new(0),
            busy_probe: Mutex::new(Arc::new(|| false)),
        });

        let weak = Arc::downgrade(&rt);
        std::thread::Builder::new()
            .name("openlid-timer".into())
            .spawn(move || Self::run_timer(weak, updates))?;

        // The runtime owns both observers. A strong callback would keep the
        // runtime and its timer worker alive after their owner is dropped.
        let rt_for_lid = Arc::downgrade(&rt);
        lid.subscribe(Arc::new(move |new_lid| {
            if let Some(rt) = rt_for_lid.upgrade() {
                rt.on_lid_change(new_lid);
            }
        }));
        let rt_for_ps = Arc::downgrade(&rt);
        power_source.subscribe(Arc::new(move |new_ps| {
            if let Some(rt) = rt_for_ps.upgrade() {
                rt.on_power_change(new_ps);
            }
        }));

        rt.reconcile();
        Ok(rt)
    }

    /// Subscribe to state changes. UI listeners must dispatch back to the
    /// main thread before touching AppKit — see `crate::main_thread::run_on_main`.
    pub fn add_listener(&self, listener: StateListener) {
        self.listeners.lock().unwrap().push(listener);
    }

    /// Replace the system-activity probe read by the in-transit detector.
    /// `menubar::run` wires this to the real load-average reader; the
    /// default (`|| false`) makes the detector behave exactly as it did
    /// before activity-awareness in any context that doesn't set it.
    pub fn set_busy_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.busy_probe.lock().unwrap() = probe;
    }

    /// Read the activity probe without holding the probe lock across the
    /// call (the probe may do FFI / blocking work).
    fn system_busy(&self) -> bool {
        let probe = self.busy_probe.lock().unwrap().clone();
        probe()
    }

    /// Force a reconcile from outside the normal lid/power/network event
    /// path. Used by the helper-recovery approval follow-up: after the
    /// user is sent to System Settings, a bounded series of these nudges
    /// the runtime to re-attempt the helper connection without waiting
    /// for an incidental hardware event.
    pub fn request_reconcile(&self) {
        self.reconcile();
        self.notify_listeners();
    }

    fn notify_listeners(&self) {
        let snap = self.snapshot();
        let listeners: Vec<StateListener> = self.listeners.lock().unwrap().clone();
        for l in &listeners {
            l(&snap);
        }
    }

    /// Set the toggle plus an optional auto-expiry instant.
    /// `until = None` means indefinite (no timer); `Some(t)` deactivates at `t`.
    /// Disabling clears any pending timer.
    pub fn set_enabled(
        self: &Arc<Self>,
        enabled: bool,
        until: Option<DateTime<Local>>,
    ) -> Result<()> {
        let effective_until = if enabled { until } else { None };
        if !enabled {
            let mut applied = self.applied.lock().unwrap();
            if !applied.system {
                // A previous denial isn't an error for an explicit Off.
                applied.error = None;
            }
        }
        {
            let mut s = self.state.lock().unwrap();
            s.enabled = enabled;
            s.until = effective_until;
        }
        self.persist_and_reconcile()?;
        if let Some(message) = &self.applied.lock().unwrap().error {
            anyhow::bail!("{message}");
        }
        Ok(())
    }

    /// One interruptible wait per runtime, regardless of how many times a
    /// countdown is changed. A timeout only asks for a fresh decision; the
    /// currently selected deadline is checked under the state lock.
    fn run_timer(runtime: Weak<Self>, updates: mpsc::Receiver<Option<DateTime<Local>>>) {
        while let Ok(mut next) = updates.recv() {
            while let Some(at) = next {
                let wait = (at - Local::now())
                    .to_std()
                    .unwrap_or_default()
                    .min(StdDuration::from_secs(60));
                match updates.recv_timeout(wait) {
                    Ok(replacement) => next = replacement,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let Some(rt) = runtime.upgrade() else {
                            return;
                        };
                        rt.request_reconcile();
                        break; // reconcile publishes the next deadline
                    }
                }
            }
        }
    }

    /// Network reachability flipped. Update state, arm or cancel the
    /// in-transit timer accordingly, then notify listeners so any UI
    /// (snapshot-driven indicators) refreshes.
    ///
    /// Called by the `MacNetworkMonitor` subscription wired up at
    /// menubar startup. Tests drive this method directly.
    pub fn on_network_change(self: &Arc<Self>, reachable: bool) {
        let now = std::time::Instant::now();
        let arm = {
            let mut s = self.state.lock().unwrap();
            s.network_reachable = reachable;
            if reachable {
                s.network_unreachable_since = None;
                // Bump the generation so any in-flight sleeper from a
                // previous unreachable window becomes a no-op.
                self.in_transit_generation.fetch_add(1, Ordering::SeqCst);
                false
            } else if s.network_unreachable_since.is_none() {
                s.network_unreachable_since = Some(now);
                true
            } else {
                // Already in an unreachable window; an earlier call armed
                // the timer. Don't double-arm.
                false
            }
        };
        if arm {
            self.arm_in_transit_timer();
        }
        self.notify_listeners();
    }

    /// Spawn a one-shot thread that wakes after the configured
    /// in-transit timeout. If, at fire time, all five guards still
    /// hold, set `enabled = false` and persist.
    ///
    /// Regaining connectivity invalidates the in-flight check.
    fn arm_in_transit_timer(self: &Arc<Self>) {
        let timeout_minutes = match self.config.lock().unwrap().in_transit_timeout_minutes {
            Some(n) if n > 0 => n,
            _ => return, // feature disabled or zero -- nothing to arm
        };
        let timeout = StdDuration::from_secs(u64::from(timeout_minutes) * 60);
        let gen = self.in_transit_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let rt = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(timeout);
            if rt.in_transit_generation.load(Ordering::SeqCst) != gen {
                // Reachability flipped back during the wait window;
                // a newer arm() superseded us (or cancelled).
                return;
            }
            rt.maybe_fire_in_transit_auto_disable(timeout);
        });
    }

    /// Read live state + the configured timeout and map the in-transit
    /// decision onto an action: `Fire` auto-disables and persists;
    /// `DeferBusy` leaves state untouched and reschedules a short recheck
    /// (the machine is working — likely a headless agent — so we must not
    /// sleep it); `Skip` does nothing.
    fn maybe_fire_in_transit_auto_disable(self: &Arc<Self>, timeout: StdDuration) {
        // Read the display + activity probes BEFORE taking the state lock,
        // so we never hold it across FFI / a blocking probe call.
        let has_external = self.display.has_external_display();
        let system_busy = self.system_busy();
        let decision = {
            let s = self.state.lock().unwrap();
            in_transit_auto_disable_decision(
                &s,
                has_external,
                system_busy,
                timeout,
                std::time::Instant::now(),
            )
        };
        match decision {
            InTransitAutoDisableDecision::Skip => {}
            InTransitAutoDisableDecision::DeferBusy => {
                tracing::info!(
                    "in-transit auto-disable deferred: guards match but the machine is \
                     busy; rechecking in {}s",
                    IN_TRANSIT_BUSY_RECHECK_INTERVAL.as_secs(),
                );
                self.arm_in_transit_busy_recheck(timeout);
            }
            InTransitAutoDisableDecision::Fire => {
                tracing::info!(
                    "in-transit auto-disable: lid closed, on battery, no external display, \
                     idle, no network for {}s; turning off",
                    timeout.as_secs(),
                );
                {
                    let mut s = self.state.lock().unwrap();
                    s.enabled = false;
                    s.until = None;
                }
                // Best-effort persist; ignore errors so a transient disk
                // issue doesn't prevent the safety deactivation.
                let _ = self.persist_and_reconcile();
            }
        }
    }

    /// Arm a generation-checked recheck after a `DeferBusy` outcome. Waits
    /// a fixed short interval, then re-evaluates with the SAME duration
    /// threshold — the network has already been unreachable past the
    /// timeout, so the recheck is really just polling for the machine to
    /// go idle. A reachability flip back to `true` bumps the generation
    /// and cancels the in-flight recheck, same as `arm_in_transit_timer`.
    fn arm_in_transit_busy_recheck(self: &Arc<Self>, timeout: StdDuration) {
        let gen = self.in_transit_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let rt = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(IN_TRANSIT_BUSY_RECHECK_INTERVAL);
            if rt.in_transit_generation.load(Ordering::SeqCst) != gen {
                return;
            }
            rt.maybe_fire_in_transit_auto_disable(timeout);
        });
    }

    /// Apply a preferences patch — atomic per-field update.
    pub fn set_preferences(self: &Arc<Self>, patch: PrefsPatch) -> Result<()> {
        // Capture the side-effect we may need to perform AFTER releasing the
        // config lock. We don't want to hold the lock across SMAppService FFI
        // calls (they can block briefly waiting for the launchd database).
        let mut start_at_login_change: Option<bool> = None;

        {
            let mut cfg = self.config.lock().unwrap();
            if let Some(v) = patch.start_at_login {
                if cfg.start_at_login != v {
                    start_at_login_change = Some(v);
                }
                cfg.start_at_login = v;
            }
            if let Some(v) = patch.activate_at_launch {
                cfg.activate_at_launch = v;
            }
            if let Some(v) = patch.battery_threshold_pct {
                cfg.battery_threshold_pct = v;
                // Propagate to the modifier the decision function reads.
                self.state.lock().unwrap().modifiers.min_battery = v;
            }
            if let Some(v) = patch.prevent_display_sleep {
                cfg.prevent_display_sleep = v;
            }
            if let Some(v) = patch.schedule {
                // Propagate to the live modifiers (read by should_prevent_sleep)
                // before persist_and_reconcile copies cfg.modifiers back out.
                self.state.lock().unwrap().modifiers.schedule = v.clone();
                cfg.modifiers.schedule = v;
            }
            if let Some(v) = patch.in_transit_timeout_minutes {
                cfg.in_transit_timeout_minutes = v;
                // If the user disables the detector while we're in an
                // unreachable window, clear the timestamp so a future
                // re-enable doesn't see stale data and fire prematurely.
                if v.is_none() {
                    self.state.lock().unwrap().network_unreachable_since = None;
                    // Invalidate any in-flight sleeper too.
                    self.in_transit_generation.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        // Persist the new config + reconcile the helper *first*, so even if
        // the SMAppService call below fails, the user's preference is saved.
        self.persist_and_reconcile()?;

        if let Some(enable) = start_at_login_change {
            let result = if enable {
                crate::launch_at_login::enable()
            } else {
                crate::launch_at_login::disable()
            };
            if let Err(e) = result {
                // Log but don't fail the whole set_preferences — the UI
                // already shows the preference as flipped, and the user can
                // re-try after fixing the underlying issue (e.g., move app
                // into /Applications). Returning an error here would roll
                // back the UI checkbox, which is a confusing UX.
                tracing::warn!("launch-at-login change failed: {e:#}");
            }
        }

        Ok(())
    }

    pub fn snapshot(&self) -> Snapshot {
        // Keep the same lock order as reconcile(). A requested state should
        // never be displayed as active if authorization was refused.
        let applied = self.applied.lock().unwrap();
        let cfg = self.config.lock().unwrap();
        let s = self.state.lock().unwrap();
        Snapshot {
            preventing_sleep_now: applied.system && should_prevent_sleep(&s, Local::now()),
            enabled: s.enabled,
            until: s.until,
            modifiers: s.modifiers.clone(),
            lid: s.lid,
            power: s.power,
            helper: match &applied.error {
                Some(message) => openlid_core::ipc::control::HelperStatus::Error {
                    message: message.clone(),
                },
                None => openlid_core::ipc::control::HelperStatus::Running,
            },
            start_at_login: cfg.start_at_login,
            activate_at_launch: cfg.activate_at_launch,
            battery_threshold_pct: cfg.battery_threshold_pct,
            prevent_display_sleep: cfg.prevent_display_sleep,
            in_transit_timeout_minutes: cfg.in_transit_timeout_minutes,
        }
    }

    fn on_lid_change(self: &Arc<Self>, new_lid: LidState) {
        let was_closing = {
            let mut s = self.state.lock().unwrap();
            let was_open = s.lid == LidState::Open;
            s.lid = new_lid;
            was_open && new_lid == LidState::Closed
        };
        self.reconcile();
        // Original Open-Lid value-prop: if we're keeping the system awake and
        // the user just closed the lid, force the display off to save battery
        // and reduce heat. Skipped if an external display is attached.
        if was_closing
            && self.snapshot().preventing_sleep_now
            && !self.display.has_external_display()
        {
            let _ = self.display.force_display_sleep();
        }
        self.notify_listeners();
    }

    fn on_power_change(self: &Arc<Self>, new_ps: PowerSource) {
        self.state.lock().unwrap().power = new_ps;
        // Battery threshold: if we drop below the configured threshold AND we
        // are currently enabled, auto-deactivate. Per Decision 2, we do NOT
        // auto-reactivate when battery recovers — the user must manually
        // toggle back on.
        let should_auto_deactivate = {
            let cfg = self.config.lock().unwrap();
            let s = self.state.lock().unwrap();
            matches!(
                (cfg.battery_threshold_pct, new_ps, s.enabled),
                (Some(threshold), PowerSource::Battery { percent }, true) if percent < threshold
            )
        };
        if should_auto_deactivate {
            tracing::info!("battery threshold reached; auto-deactivating sleep prevention");
            let mut s = self.state.lock().unwrap();
            s.enabled = false;
            s.until = None;
            drop(s);
            // Best-effort persist; ignore errors so a transient disk issue
            // doesn't prevent the safety deactivation from happening.
            let _ = self.persist_and_reconcile();
        } else {
            self.request_reconcile();
        }
    }

    fn persist_and_reconcile(&self) -> Result<()> {
        // Serialize writes to the shared config.tmp file. A countdown is
        // session-only: persisting "on" without the deadline would silently
        // turn it into an indefinite session on the next launch.
        let saved = {
            let mut cfg = self.config.lock().unwrap();
            let s = self.state.lock().unwrap();
            cfg.enabled = s.enabled && s.until.is_none();
            cfg.modifiers = s.modifiers.clone();
            drop(s);
            cfg.save(&self.config_path)
        };
        // Even if the disk is unavailable we must release sleep prevention
        // on cancellation and enforce the current deadline.
        self.request_reconcile();
        saved?;
        Ok(())
    }

    /// Release runtime side-effects (helper sleep prevention + display
    /// IOPMAssertion) without mutating `AppState` or persisting to disk.
    /// Used by the quit handler so quitting the app does NOT silently
    /// overwrite the user's `enabled` toggle. The assertion is also
    /// released by macOS automatically on process exit; doing it
    /// explicitly here just keeps `pmset -g assertions` and
    /// `pmset -g | grep SleepDisabled` clean immediately instead of
    /// waiting for the helper's 15-second idle-exit.
    pub fn shutdown_cleanup(&self) {
        let mut applied = self.applied.lock().unwrap();
        applied.stopped = true;
        let _ = self.timer.send(None);
        if let Err(e) = self.power.allow_sleep() {
            tracing::warn!("shutdown_cleanup: allow_sleep failed: {e:#}");
        }
        if let Err(e) = self.display.allow_display_sleep() {
            tracing::warn!("shutdown_cleanup: allow_display_sleep failed: {e:#}");
        }
    }

    fn reconcile(&self) {
        let mut applied = self.applied.lock().unwrap();
        if applied.stopped {
            return;
        }
        let (mut desired, mut next) = {
            let mut s = self.state.lock().unwrap();
            let now = Local::now();
            if s.until.is_some_and(|t| t <= now) {
                tracing::info!("timer expired; auto-deactivating");
                s.enabled = false;
                s.until = None;
            }
            (should_prevent_sleep(&s, now), next_check(&s, now))
        };

        let interrupted = applied.system && desired && self.power.session_ended();
        if interrupted || applied.system != desired {
            let r = if interrupted {
                // A separate process ended this session. Never prompt to
                // silently take it back, especially with the lid closed.
                if self.power.allow_sleep().is_ok() {
                    applied.system = false;
                }
                Err(openlid_core::platform::PlatformError::Native(
                    "Power session ended".into(),
                ))
            } else if desired {
                self.power.prevent_sleep()
            } else {
                self.power.allow_sleep()
            };
            match r {
                Ok(()) => {
                    applied.error = None;
                    tracing::info!("reconcile: prevent_sleep = {desired}");
                    applied.system = desired;
                }
                Err(e) => {
                    tracing::error!("reconcile failed: {e}");
                    applied.error = Some(e.to_string());
                    // Local builds prompt interactively. Cancel means stop,
                    // never re-prompt on the next power or clock event.
                    if desired && cfg!(any(feature = "local-session", feature = "local-daemon")) {
                        let mut cfg = self.config.lock().unwrap();
                        let mut state = self.state.lock().unwrap();
                        state.enabled = false;
                        state.until = None;
                        cfg.enabled = false;
                        let _ = cfg.save(&self.config_path);
                        desired = false;
                        next = None;
                    }
                }
            }
        } else if !desired && self.state.lock().unwrap().enabled {
            applied.error = None;
        }
        if desired && applied.system {
            // Authorization may outlast the original timer. Do not show or
            // hold a session that already expired while the dialog was up.
            let state = self.state.lock().unwrap();
            if !should_prevent_sleep(&state, Local::now()) {
                drop(state);
                drop(applied);
                self.reconcile();
                return;
            }
        }

        // (2) Display-sleep prevention via IOPMAssertion. When enabled, keep
        // macOS's idle-display lock path suppressed for local and remote
        // sessions alike. Explicit display-sleep calls on lid close remain a
        // separate battery-saving side effect.
        let pref = self.config.lock().unwrap().prevent_display_sleep;
        let want_assertion = desired && applied.system && pref;
        if applied.display != want_assertion {
            let r = if want_assertion {
                self.display.prevent_display_sleep()
            } else {
                self.display.allow_display_sleep()
            };
            match r {
                Ok(()) => {
                    tracing::info!("reconcile: display_assertion_held = {want_assertion}");
                    applied.display = want_assertion;
                }
                Err(e) => {
                    tracing::error!("display-assertion reconcile failed: {e}");
                }
            }
        }

        // A transient failure on expiry must not leave the Mac awake until
        // the next unrelated hardware event.
        if (!desired && applied.system) || (!want_assertion && applied.display) {
            let retry = Local::now() + chrono::Duration::seconds(15);
            next = Some(next.map_or(retry, |at| at.min(retry)));
        }
        // Detect a restarted helper even during an indefinite session.
        if desired && cfg!(feature = "local-daemon") && next.is_none() {
            next = Some(Local::now() + chrono::Duration::minutes(1));
        }
        let _ = self.timer.send(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openlid_core::platform::PlatformError;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    #[derive(Default)]
    struct MockPower {
        prevent_calls: AtomicU32,
        allow_calls: AtomicU32,
        refuse: AtomicBool,
        interrupted: AtomicBool,
    }
    impl PowerController for MockPower {
        fn prevent_sleep(&self) -> Result<(), PlatformError> {
            self.prevent_calls.fetch_add(1, Ordering::SeqCst);
            if self.refuse.load(Ordering::SeqCst) {
                return Err(PlatformError::Native("Denied".into()));
            }
            Ok(())
        }
        fn session_ended(&self) -> bool {
            self.interrupted.load(Ordering::SeqCst)
        }
        fn allow_sleep(&self) -> Result<(), PlatformError> {
            self.allow_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct MockLid {
        state: Mutex<LidState>,
        cb: Mutex<Option<openlid_core::platform::LidStateCallback>>,
    }
    impl MockLid {
        fn new(s: LidState) -> Self {
            Self {
                state: Mutex::new(s),
                cb: Mutex::new(None),
            }
        }
        /// Simulate a lid-state change by invoking the stored callback, the
        /// same way the real IOKit clamshell observer does.
        fn fire(&self, new: LidState) {
            *self.state.lock().unwrap() = new;
            let guard = self.cb.lock().unwrap();
            if let Some(cb) = guard.as_ref() {
                cb(new);
            }
        }
    }
    impl LidObserver for MockLid {
        fn current(&self) -> LidState {
            *self.state.lock().unwrap()
        }
        fn subscribe(&self, cb: openlid_core::platform::LidStateCallback) {
            *self.cb.lock().unwrap() = Some(cb);
        }
    }

    #[derive(Default)]
    struct MockPs {
        cb: Mutex<Option<openlid_core::platform::PowerSourceCallback>>,
        initial: Mutex<PowerSource>,
    }
    impl MockPs {
        /// Simulate a power-source change by invoking the stored callback,
        /// the same way the real IOKit monitor does.
        fn fire(&self, new: PowerSource) {
            let guard = self.cb.lock().unwrap();
            if let Some(cb) = guard.as_ref() {
                cb(new);
            }
        }
    }
    impl PowerSourceMonitor for MockPs {
        fn current(&self) -> PowerSource {
            *self.initial.lock().unwrap()
        }
        fn subscribe(&self, cb: openlid_core::platform::PowerSourceCallback) {
            *self.cb.lock().unwrap() = Some(cb);
        }
    }

    #[derive(Default)]
    struct MockDisplay {
        external: AtomicBool,
        sleep_calls: AtomicU32,
        // Assertion-lifecycle bookkeeping. `held` reflects the current state
        // as the runtime believes it; the two counters give tests a way to
        // assert how many transitions happened, separately from the final
        // state.
        held: AtomicBool,
        acquire_calls: AtomicU32,
        release_calls: AtomicU32,
    }
    impl DisplayController for MockDisplay {
        fn has_external_display(&self) -> bool {
            self.external.load(Ordering::SeqCst)
        }
        fn force_display_sleep(&self) -> Result<(), PlatformError> {
            self.sleep_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn prevent_display_sleep(&self) -> Result<(), PlatformError> {
            self.acquire_calls.fetch_add(1, Ordering::SeqCst);
            self.held.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn allow_display_sleep(&self) -> Result<(), PlatformError> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            self.held.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn enabling_calls_prevent_once_regardless_of_lid() {
        // Post-mode-removal: enable always means prevent sleep, lid-agnostic.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let power = Arc::new(MockPower::default());
        let lid = Arc::new(MockLid::new(LidState::Open));
        let ps = Arc::new(MockPs::default());
        let disp = Arc::new(MockDisplay::default());
        let rt = StateRuntime::new(power.clone(), lid, ps, disp, cfg).unwrap();
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 0);
        rt.set_enabled(true, None).unwrap();
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
        // Idempotent: re-enabling doesn't re-call
        rt.set_enabled(true, None).unwrap();
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn disabling_clears_pending_timer() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let power = Arc::new(MockPower::default());
        let lid = Arc::new(MockLid::new(LidState::Closed));
        let ps = Arc::new(MockPs::default());
        let disp = Arc::new(MockDisplay::default());
        let rt = StateRuntime::new(power, lid, ps, disp, cfg).unwrap();
        rt.set_enabled(true, Some(Local::now() + chrono::Duration::hours(1)))
            .unwrap();
        assert!(rt.snapshot().until.is_some());
        rt.set_enabled(false, None).unwrap();
        assert!(rt.snapshot().until.is_none());
    }

    // --- helpers ------------------------------------------------------------

    type TestRt = Arc<StateRuntime<MockPower, MockLid, MockPs, MockDisplay>>;
    type TestFixture = (
        TestRt,
        Arc<MockPower>,
        Arc<MockPs>,
        Arc<MockDisplay>,
        tempfile::TempDir,
    );

    fn fresh_runtime() -> TestFixture {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let power = Arc::new(MockPower::default());
        let lid = Arc::new(MockLid::new(LidState::Open));
        let ps = Arc::new(MockPs::default());
        let disp = Arc::new(MockDisplay::default());
        let rt = StateRuntime::new(power.clone(), lid, ps.clone(), disp.clone(), cfg).unwrap();
        (rt, power, ps, disp, dir)
    }

    #[cfg(any(feature = "local-session", feature = "local-daemon"))]
    #[test]
    fn denied_or_interrupted_session_stays_off_until_reenabled() {
        let (rt, power, _, display, dir) = fresh_runtime();
        power.refuse.store(true, Ordering::SeqCst);
        assert!(rt
            .set_enabled(true, Some(Local::now() + chrono::Duration::minutes(30)))
            .is_err());
        rt.request_reconcile();
        assert!(!rt.snapshot().enabled);
        assert!(rt.snapshot().until.is_none());
        assert!(!display.held.load(Ordering::SeqCst));
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
        assert!(rt.set_enabled(false, None).is_ok());
        assert!(rt.applied.lock().unwrap().error.is_none());
        power.refuse.store(false, Ordering::SeqCst);
        rt.set_enabled(true, None).unwrap();
        assert!(rt.snapshot().preventing_sleep_now);
        power.interrupted.store(true, Ordering::SeqCst);
        rt.request_reconcile();
        assert!(!rt.snapshot().enabled);
        assert!(!display.held.load(Ordering::SeqCst));
        assert!(
            !Config::load(&dir.path().join("config.toml"))
                .unwrap()
                .enabled
        );
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 2);
    }

    // --- timer expiry -------------------------------------------------------

    #[test]
    fn snapshot_reports_preventing_false_when_timer_is_in_the_past() {
        // Verify the pure decision function via the runtime: if `until` is in
        // the past, `preventing_sleep_now` is false even when `enabled = true`.
        // We avoid sleeping on a thread by writing a past `until` directly.
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        {
            let mut s = rt.state.lock().unwrap();
            s.enabled = true;
            s.until = Some(Local::now() - chrono::Duration::seconds(1));
        }
        assert!(!rt.snapshot().preventing_sleep_now);
    }

    #[test]
    fn reconcile_clears_enabled_when_timer_expired() {
        // Drive the runtime's own reconcile path (not just the pure helper):
        // set a past `until`, call `set_enabled` to force reconcile, and
        // observe that the runtime cleared `enabled` and `until`.
        let (rt, power, _ps, _disp, _dir) = fresh_runtime();
        // Set a future timer so reconcile arms prevent_sleep first.
        rt.set_enabled(true, Some(Local::now() + chrono::Duration::hours(1)))
            .unwrap();
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
        // Now rewrite `until` to the past directly, then bounce reconcile.
        {
            let mut s = rt.state.lock().unwrap();
            s.until = Some(Local::now() - chrono::Duration::seconds(1));
        }
        // Toggling enabled triggers reconcile, which sees the expired timer
        // and clears `enabled`.
        rt.set_enabled(true, Some(Local::now() - chrono::Duration::seconds(1)))
            .unwrap();
        let snap = rt.snapshot();
        assert!(!snap.enabled);
        assert!(snap.until.is_none());
        assert!(!snap.preventing_sleep_now);
        // We should have called allow_sleep at least once now that we
        // transitioned from prevented to not-prevented.
        assert!(power.allow_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn future_timer_keeps_prevention_active() {
        let (rt, power, _ps, _disp, _dir) = fresh_runtime();
        rt.set_enabled(true, Some(Local::now() + chrono::Duration::hours(1)))
            .unwrap();
        assert!(rt.snapshot().preventing_sleep_now);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn replacing_a_long_countdown_with_a_short_one_releases_without_hardware_events() {
        let (rt, power, _ps, display, dir) = fresh_runtime();
        let (tx, rx) = mpsc::channel();
        rt.add_listener(Arc::new(move |snap| {
            if !snap.enabled {
                let _ = tx.send(snap.clone());
            }
        }));
        rt.set_enabled(true, Some(Local::now() + chrono::Duration::hours(1)))
            .unwrap();
        rt.set_enabled(
            true,
            Some(Local::now() + chrono::Duration::milliseconds(300)),
        )
        .unwrap();

        let expired = rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
        assert!(expired.until.is_none());
        assert!(!expired.preventing_sleep_now);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
        assert_eq!(power.allow_calls.load(Ordering::SeqCst), 1);
        assert!(!display.held.load(Ordering::SeqCst));
        assert!(
            !Config::load(&dir.path().join("config.toml"))
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn timed_session_is_not_restored_as_indefinite_after_quit() {
        let (rt, power, ps, display, dir) = fresh_runtime();
        let path = dir.path().join("config.toml");
        rt.set_enabled(true, None).unwrap();
        let until = Local::now() + chrono::Duration::hours(2);
        rt.set_enabled(true, Some(until)).unwrap();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(20)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rt.snapshot().until, Some(until));
        assert!(!Config::load(&path).unwrap().enabled);
        rt.shutdown_cleanup();
        rt.request_reconcile(); // a callback already in flight at quit
        assert!(!display.held.load(Ordering::SeqCst));
        let weak = Arc::downgrade(&rt);
        drop(rt);
        assert!(
            weak.upgrade().is_none(),
            "the timer must not retain the runtime"
        );

        let lid = Arc::new(MockLid::new(LidState::Open));
        let next = StateRuntime::new(power.clone(), lid, ps, display, path).unwrap();
        assert!(!next.snapshot().enabled);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stale_expiry_cannot_disable_a_replacement_or_indefinite_session() {
        let (rt, power, _ps, _display, dir) = fresh_runtime();
        let now = Local::now();
        let later = now + chrono::Duration::hours(2);
        rt.set_enabled(true, Some(now + chrono::Duration::hours(1)))
            .unwrap();
        rt.set_enabled(true, Some(later)).unwrap();
        rt.request_reconcile(); // stale timeout re-reads the live deadline
        assert_eq!(rt.snapshot().until, Some(later));
        rt.set_enabled(true, None).unwrap();
        rt.request_reconcile();
        assert!(rt.snapshot().preventing_sleep_now);
        assert!(rt.snapshot().until.is_none());
        assert!(
            Config::load(&dir.path().join("config.toml"))
                .unwrap()
                .enabled
        );
        assert_eq!(power.allow_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn countdown_respects_schedule_and_low_battery() {
        use openlid_core::mode::DaysOfWeek;
        let (rt, power, ps, _display, _dir) = fresh_runtime();
        let now = Local::now();
        rt.set_preferences(PrefsPatch {
            schedule: Some(Some(Schedule {
                days: DaysOfWeek::all(),
                start: (now + chrono::Duration::hours(1)).time(),
                end: (now + chrono::Duration::hours(2)).time(),
            })),
            battery_threshold_pct: Some(Some(20)),
            ..Default::default()
        })
        .unwrap();
        let until = now + chrono::Duration::hours(3);
        rt.set_enabled(true, Some(until)).unwrap();
        assert!(!rt.snapshot().preventing_sleep_now);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 0);
        rt.set_preferences(PrefsPatch {
            schedule: Some(None),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rt.snapshot().until, Some(until));
        assert!(rt.snapshot().preventing_sleep_now);
        ps.fire(PowerSource::Battery { percent: 15 });
        ps.fire(PowerSource::Ac);
        assert!(!rt.snapshot().enabled);
        assert!(rt.snapshot().until.is_none());
        assert_eq!(power.allow_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn check_earliest_of_overnight_schedule_edge_or_one_shot_expiry() {
        use chrono::{NaiveTime, TimeZone};
        use openlid_core::mode::DaysOfWeek;
        let now = Local.with_ymd_and_hms(2026, 1, 14, 23, 30, 0).unwrap();
        let mut state = AppState {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(next_check(&state, now), None);
        state.modifiers.schedule = Some(Schedule {
            days: DaysOfWeek::all(),
            start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        });
        let end = now + chrono::Duration::minutes(150);
        assert_eq!(next_check(&state, now), Some(end));
        assert_eq!(
            next_check(&state, end),
            Some(end + chrono::Duration::hours(20))
        );
        state.until = Some(now + chrono::Duration::minutes(10));
        assert_eq!(next_check(&state, now), state.until);
        state.enabled = false;
        assert_eq!(next_check(&state, now), None);
    }

    #[test]
    fn failed_config_save_does_not_prevent_cancelling_a_timer() {
        let (rt, power, _ps, display, dir) = fresh_runtime();
        rt.set_enabled(true, Some(Local::now() + chrono::Duration::hours(1)))
            .unwrap();
        std::fs::create_dir(dir.path().join("config.toml.tmp")).unwrap();
        assert!(rt.set_enabled(false, None).is_err());
        assert_eq!(power.allow_calls.load(Ordering::SeqCst), 1);
        assert!(!display.held.load(Ordering::SeqCst));
        assert!(rt.snapshot().until.is_none());
    }

    // --- battery threshold --------------------------------------------------

    #[test]
    fn battery_below_threshold_auto_deactivates_when_enabled() {
        let (rt, power, ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(20)),
            ..Default::default()
        })
        .unwrap();
        rt.set_enabled(true, None).unwrap();
        assert!(rt.snapshot().enabled);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);

        // Fire a power-change event: dropped to 15% battery.
        ps.fire(PowerSource::Battery { percent: 15 });

        let snap = rt.snapshot();
        assert!(
            !snap.enabled,
            "should auto-deactivate at battery < threshold"
        );
        assert!(snap.until.is_none());
        assert!(power.allow_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn battery_at_or_above_threshold_does_not_deactivate() {
        let (rt, _power, ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(20)),
            ..Default::default()
        })
        .unwrap();
        rt.set_enabled(true, None).unwrap();
        // 25% is above the 20% threshold — should NOT auto-deactivate.
        ps.fire(PowerSource::Battery { percent: 25 });
        assert!(rt.snapshot().enabled);
        // 20% is at the threshold — strict `<` means it should also stay on.
        ps.fire(PowerSource::Battery { percent: 20 });
        assert!(rt.snapshot().enabled);
    }

    #[test]
    fn battery_threshold_does_not_reactivate_after_recovery() {
        // Per Decision 2: once auto-deactivated, recovering battery does
        // NOT flip enabled back on — the user must do that explicitly.
        let (rt, _power, ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(20)),
            ..Default::default()
        })
        .unwrap();
        rt.set_enabled(true, None).unwrap();
        ps.fire(PowerSource::Battery { percent: 10 }); // drops below
        assert!(!rt.snapshot().enabled);
        ps.fire(PowerSource::Ac); // plugged back in
        assert!(!rt.snapshot().enabled, "must not auto-reactivate");
    }

    #[test]
    fn battery_threshold_does_not_deactivate_when_already_disabled() {
        // Edge: if enabled is already false, the power-change handler must
        // not flip anything just because battery is low.
        let (rt, power, ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(50)),
            ..Default::default()
        })
        .unwrap();
        assert!(!rt.snapshot().enabled);
        ps.fire(PowerSource::Battery { percent: 5 });
        assert!(!rt.snapshot().enabled);
        // Should never have called prevent_sleep, and allow_sleep was either
        // never called or only on the initial reconcile (mock starts in
        // "no last applied" state, so first reconcile may be a no-op).
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 0);
    }

    // --- listener notification ---------------------------------------------

    #[test]
    fn listener_fires_on_state_change_with_snapshot() {
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        let fires = Arc::new(AtomicU32::new(0));
        let last_enabled = Arc::new(AtomicBool::new(false));
        let f = fires.clone();
        let le = last_enabled.clone();
        rt.add_listener(Arc::new(move |snap| {
            f.fetch_add(1, Ordering::SeqCst);
            le.store(snap.enabled, Ordering::SeqCst);
        }));
        rt.set_enabled(true, None).unwrap();
        assert!(fires.load(Ordering::SeqCst) >= 1);
        assert!(last_enabled.load(Ordering::SeqCst));
        rt.set_enabled(false, None).unwrap();
        assert!(!last_enabled.load(Ordering::SeqCst));
    }

    #[test]
    fn listener_fires_on_power_source_event() {
        // Power-source events go through on_power_change, which always calls
        // notify_listeners at the end.
        let (rt, _power, ps, _disp, _dir) = fresh_runtime();
        let fires = Arc::new(AtomicU32::new(0));
        let f = fires.clone();
        rt.add_listener(Arc::new(move |_snap| {
            f.fetch_add(1, Ordering::SeqCst);
        }));
        let before = fires.load(Ordering::SeqCst);
        ps.fire(PowerSource::Battery { percent: 80 });
        assert!(fires.load(Ordering::SeqCst) > before);
    }

    #[test]
    fn multiple_listeners_all_fire() {
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        let a = Arc::new(AtomicU32::new(0));
        let b = Arc::new(AtomicU32::new(0));
        let aa = a.clone();
        let bb = b.clone();
        rt.add_listener(Arc::new(move |_| {
            aa.fetch_add(1, Ordering::SeqCst);
        }));
        rt.add_listener(Arc::new(move |_| {
            bb.fetch_add(1, Ordering::SeqCst);
        }));
        rt.set_enabled(true, None).unwrap();
        assert!(a.load(Ordering::SeqCst) >= 1);
        assert!(b.load(Ordering::SeqCst) >= 1);
    }

    // --- PrefsPatch ---------------------------------------------------------

    #[test]
    fn prefs_patch_updates_only_some_fields() {
        // Each `None` in the patch leaves the corresponding field untouched.
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            // Exercise a preference backed by a mock, not SMAppService.
            prevent_display_sleep: Some(false),
            ..Default::default()
        })
        .unwrap();
        let snap1 = rt.snapshot();
        assert!(!snap1.prevent_display_sleep);

        // Patch with all-None should not alter prior settings.
        rt.set_preferences(PrefsPatch::default()).unwrap();
        let snap2 = rt.snapshot();
        assert_eq!(snap2.prevent_display_sleep, snap1.prevent_display_sleep);
        assert_eq!(snap2.start_at_login, snap1.start_at_login);
        assert_eq!(snap2.activate_at_launch, snap1.activate_at_launch);
        assert_eq!(snap2.battery_threshold_pct, snap1.battery_threshold_pct);
    }

    #[test]
    fn prefs_patch_battery_threshold_propagates_to_modifiers() {
        // Setting the threshold via PrefsPatch should also push the value
        // into state.modifiers.min_battery so should_prevent_sleep sees it.
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            battery_threshold_pct: Some(Some(40)),
            ..Default::default()
        })
        .unwrap();
        let s = rt.state.lock().unwrap();
        assert_eq!(s.modifiers.min_battery, Some(40));
    }

    #[test]
    fn prefs_patch_schedule_some_some_applies() {
        // Applying Some(Some(schedule)) must (1) update the persisted modifier
        // so the snapshot exposes it to clients, and (2) push it into
        // state.modifiers.schedule so should_prevent_sleep sees the gate.
        use chrono::NaiveTime;
        use openlid_core::mode::{DaysOfWeek, Schedule};
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        let sched = Schedule {
            days: DaysOfWeek::all(),
            start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
        };
        rt.set_preferences(PrefsPatch {
            schedule: Some(Some(sched.clone())),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            rt.state.lock().unwrap().modifiers.schedule.as_ref(),
            Some(&sched),
            "schedule must be reflected in live state.modifiers",
        );
        assert_eq!(
            rt.snapshot().modifiers.schedule.as_ref(),
            Some(&sched),
            "schedule must be reflected in the snapshot served to clients",
        );
    }

    #[test]
    fn prefs_patch_schedule_some_none_clears() {
        // Some(None) is the explicit "clear" signal. Setting then clearing
        // must remove the schedule from the live state and the snapshot.
        use chrono::NaiveTime;
        use openlid_core::mode::{DaysOfWeek, Schedule};
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            schedule: Some(Some(Schedule {
                days: DaysOfWeek::all(),
                start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
            })),
            ..Default::default()
        })
        .unwrap();
        assert!(rt.state.lock().unwrap().modifiers.schedule.is_some());
        rt.set_preferences(PrefsPatch {
            schedule: Some(None),
            ..Default::default()
        })
        .unwrap();
        assert!(rt.state.lock().unwrap().modifiers.schedule.is_none());
        assert!(rt.snapshot().modifiers.schedule.is_none());
    }

    #[test]
    fn prefs_patch_schedule_none_leaves_alone() {
        // Outer None on the schedule field means "do not touch". A
        // PrefsPatch::default() must not wipe a previously-set schedule.
        // This is the round-trip that the menubar UI relies on: changing
        // one preference shouldn't accidentally clear another.
        use chrono::NaiveTime;
        use openlid_core::mode::{DaysOfWeek, Schedule};
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        let sched = Schedule {
            days: DaysOfWeek::all(),
            start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
        };
        rt.set_preferences(PrefsPatch {
            schedule: Some(Some(sched.clone())),
            ..Default::default()
        })
        .unwrap();
        rt.set_preferences(PrefsPatch {
            activate_at_launch: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            rt.state.lock().unwrap().modifiers.schedule.as_ref(),
            Some(&sched),
            "unrelated PrefsPatch must not clear the schedule",
        );
    }

    #[test]
    fn prefs_patch_activate_at_launch_toggles_independently() {
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.set_preferences(PrefsPatch {
            activate_at_launch: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert!(rt.snapshot().activate_at_launch);
        rt.set_preferences(PrefsPatch {
            activate_at_launch: Some(false),
            ..Default::default()
        })
        .unwrap();
        assert!(!rt.snapshot().activate_at_launch);
    }

    // --- display-sleep assertion -------------------------------------------

    /// Like `fresh_runtime`, but also returns the lid so tests can fire
    /// lid-change events. Default lid state is Open.
    fn fresh_runtime_with_lid() -> (
        TestRt,
        Arc<MockPower>,
        Arc<MockLid>,
        Arc<MockPs>,
        Arc<MockDisplay>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let power = Arc::new(MockPower::default());
        let lid = Arc::new(MockLid::new(LidState::Open));
        let ps = Arc::new(MockPs::default());
        let disp = Arc::new(MockDisplay::default());
        let rt =
            StateRuntime::new(power.clone(), lid.clone(), ps.clone(), disp.clone(), cfg).unwrap();
        (rt, power, lid, ps, disp, dir)
    }

    #[test]
    fn enabling_acquires_display_assertion_by_default() {
        // Default config has prevent_display_sleep=true and the fixture
        // starts with lid open / no external display. Enabling sleep
        // prevention must therefore acquire the display assertion exactly
        // once.
        let (rt, _power, _lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_enabled(true, None).unwrap();
        assert!(disp.held.load(Ordering::SeqCst));
        assert_eq!(disp.acquire_calls.load(Ordering::SeqCst), 1);
        // Idempotent: re-enabling does not re-acquire.
        rt.set_enabled(true, None).unwrap();
        assert_eq!(disp.acquire_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn enabling_with_lid_closed_acquires_display_assertion_for_remote_access() {
        // VNC/headless use: a closed lid without an external display still
        // needs the idle-display assertion when the preference is enabled,
        // otherwise macOS can idle-lock the remote session.
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let power = Arc::new(MockPower::default());
        let lid = Arc::new(MockLid::new(LidState::Closed));
        let ps = Arc::new(MockPs::default());
        let disp = Arc::new(MockDisplay::default());
        let rt = StateRuntime::new(power, lid, ps, disp.clone(), cfg).unwrap();

        rt.set_enabled(true, None).unwrap();

        assert!(
            disp.held.load(Ordering::SeqCst),
            "closed-lid remote access should keep the display-idle assertion held"
        );
    }

    #[test]
    fn disabling_releases_display_assertion() {
        let (rt, _power, _lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_enabled(true, None).unwrap();
        assert!(disp.held.load(Ordering::SeqCst));
        rt.set_enabled(false, None).unwrap();
        assert!(!disp.held.load(Ordering::SeqCst));
        assert_eq!(disp.release_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn closing_lid_with_no_external_display_keeps_assertion_for_remote_access() {
        // VNC/headless use: closing the lid without an external display must
        // keep the idle-display assertion held so macOS does not idle-lock
        // the remote session while OpenLid is active.
        let (rt, _power, lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_enabled(true, None).unwrap();
        assert!(disp.held.load(Ordering::SeqCst));

        lid.fire(LidState::Closed);
        assert!(
            disp.held.load(Ordering::SeqCst),
            "closed-lid remote access should keep the display-idle assertion held"
        );

        lid.fire(LidState::Open);
        assert!(
            disp.held.load(Ordering::SeqCst),
            "lid re-opened => assertion should still be held"
        );
        assert_eq!(disp.acquire_calls.load(Ordering::SeqCst), 1);
        assert_eq!(disp.release_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn closing_lid_with_external_display_keeps_assertion_held() {
        // External display present: closing the lid must NOT release the
        // assertion — the external display still needs to stay awake.
        let (rt, _power, lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        disp.external.store(true, Ordering::SeqCst);
        rt.set_enabled(true, None).unwrap();
        assert!(disp.held.load(Ordering::SeqCst));

        lid.fire(LidState::Closed);
        assert!(
            disp.held.load(Ordering::SeqCst),
            "external display attached => assertion stays held when lid closes"
        );
        assert_eq!(disp.release_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn opt_out_means_no_assertion_even_when_enabled() {
        // Users who want the screen to lock on idle set
        // prevent_display_sleep=false. The runtime must respect this and
        // skip the assertion entirely, even though system-sleep prevention
        // is still on.
        let (rt, power, _lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_preferences(PrefsPatch {
            prevent_display_sleep: Some(false),
            ..Default::default()
        })
        .unwrap();
        rt.set_enabled(true, None).unwrap();
        assert!(rt.snapshot().preventing_sleep_now);
        assert_eq!(power.prevent_calls.load(Ordering::SeqCst), 1);
        assert!(!disp.held.load(Ordering::SeqCst));
        assert_eq!(disp.acquire_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn flipping_opt_out_to_true_acquires_assertion_immediately() {
        // Re-enabling the preference while already-enabled must take effect
        // without requiring the user to toggle the main switch.
        let (rt, _power, _lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_preferences(PrefsPatch {
            prevent_display_sleep: Some(false),
            ..Default::default()
        })
        .unwrap();
        rt.set_enabled(true, None).unwrap();
        assert!(!disp.held.load(Ordering::SeqCst));
        rt.set_preferences(PrefsPatch {
            prevent_display_sleep: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert!(disp.held.load(Ordering::SeqCst));
    }

    #[test]
    fn shutdown_cleanup_releases_runtime_resources_but_preserves_persisted_enabled() {
        // Regression for the quit-bug: the menubar Quit handler used to
        // call `set_enabled(false, None)` to release the helper, but that
        // also persisted `enabled = false` to disk — so every relaunch
        // came up as Off, silently overwriting the user's last toggle.
        // The replacement `shutdown_cleanup` must release the runtime
        // side-effects WITHOUT touching state or disk.
        let (rt, power, _lid, _ps, disp, dir) = fresh_runtime_with_lid();
        let cfg_path = dir.path().join("config.toml");

        rt.set_enabled(true, None).unwrap();
        assert!(disp.held.load(Ordering::SeqCst));
        assert!(
            openlid_core::config::Config::load(&cfg_path)
                .unwrap()
                .enabled,
            "precondition: set_enabled(true) should persist enabled = true"
        );

        rt.shutdown_cleanup();

        // Runtime side-effects released.
        assert!(power.allow_calls.load(Ordering::SeqCst) >= 1);
        assert!(disp.release_calls.load(Ordering::SeqCst) >= 1);
        assert!(!disp.held.load(Ordering::SeqCst));

        // But the persisted toggle survives, so the next launch's
        // "restore last state" comes up as On — which is what the user
        // had configured.
        assert!(
            openlid_core::config::Config::load(&cfg_path)
                .unwrap()
                .enabled,
            "shutdown_cleanup must not flip persisted enabled"
        );
        assert!(
            rt.snapshot().enabled,
            "shutdown_cleanup must not flip in-memory enabled either"
        );
    }

    #[test]
    fn lid_closes_with_no_external_display_still_forces_display_sleep() {
        // Sanity guard: regardless of the new assertion machinery, the
        // original Open-Lid value-prop of force-display-sleep on lid close
        // (with no external display) must still fire. This is the behavior
        // the user explicitly asked us to preserve.
        let (rt, _power, lid, _ps, disp, _dir) = fresh_runtime_with_lid();
        rt.set_enabled(true, None).unwrap();
        lid.fire(LidState::Closed);
        assert_eq!(
            disp.sleep_calls.load(Ordering::SeqCst),
            1,
            "force_display_sleep should fire on lid-close without external display"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // In-transit auto-disable: on_network_change bookkeeping +
    // maybe_fire_in_transit_auto_disable predicate-driven fire.
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn on_network_change_unreachable_sets_unreachable_since() {
        // The Instant timestamp is what the duration check measures
        // from. Without it the timer would never trip.
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        assert!(rt.state.lock().unwrap().network_unreachable_since.is_none());
        rt.on_network_change(false);
        assert!(rt.state.lock().unwrap().network_unreachable_since.is_some());
        assert!(!rt.state.lock().unwrap().network_reachable);
    }

    #[test]
    fn on_network_change_reachable_clears_unreachable_since() {
        // Network came back -- cancel the in-flight timer (via the
        // generation counter) and clear the timestamp so a future
        // unreachable starts a fresh measurement.
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.on_network_change(false);
        let gen_before = rt.in_transit_generation.load(Ordering::SeqCst);
        rt.on_network_change(true);
        assert!(rt.state.lock().unwrap().network_unreachable_since.is_none());
        assert!(rt.state.lock().unwrap().network_reachable);
        assert!(
            rt.in_transit_generation.load(Ordering::SeqCst) > gen_before,
            "reachable flip must bump the generation to invalidate in-flight sleepers"
        );
    }

    #[test]
    fn on_network_change_repeated_unreachable_does_not_reset_timestamp() {
        // If we get two `false` callbacks in a row without an
        // intervening `true`, the second must not re-arm or reset the
        // timestamp (which would push the auto-disable out by another
        // full window).
        let (rt, _power, _ps, _disp, _dir) = fresh_runtime();
        rt.on_network_change(false);
        let first = rt.state.lock().unwrap().network_unreachable_since;
        std::thread::sleep(StdDuration::from_millis(5));
        rt.on_network_change(false);
        let second = rt.state.lock().unwrap().network_unreachable_since;
        assert_eq!(
            first, second,
            "two unreachable callbacks in a row must keep the original timestamp"
        );
    }

    #[test]
    fn maybe_fire_in_transit_disables_when_all_guards_pass() {
        // The integration path: arrange state so the pure predicate
        // returns true, call the fire helper, observe enabled is now
        // false and persisted.
        let (rt, _power, _ps, disp, _dir) = fresh_runtime();
        // Set the toggle on and put the world in the in-transit shape.
        rt.set_enabled(true, None).unwrap();
        {
            let mut s = rt.state.lock().unwrap();
            s.lid = LidState::Closed;
            s.power = PowerSource::Battery { percent: 50 };
            s.network_reachable = false;
            s.network_unreachable_since =
                Some(std::time::Instant::now() - StdDuration::from_secs(300));
        }
        disp.external.store(false, Ordering::SeqCst);
        rt.maybe_fire_in_transit_auto_disable(StdDuration::from_secs(120));
        assert!(
            !rt.state.lock().unwrap().enabled,
            "should have auto-disabled"
        );
    }

    #[test]
    fn maybe_fire_in_transit_noop_when_external_display_attached() {
        // Clamshell mode -- must not fire even if all other guards hold.
        let (rt, _power, _ps, disp, _dir) = fresh_runtime();
        rt.set_enabled(true, None).unwrap();
        {
            let mut s = rt.state.lock().unwrap();
            s.lid = LidState::Closed;
            s.power = PowerSource::Battery { percent: 50 };
            s.network_unreachable_since =
                Some(std::time::Instant::now() - StdDuration::from_secs(300));
        }
        disp.external.store(true, Ordering::SeqCst);
        rt.maybe_fire_in_transit_auto_disable(StdDuration::from_secs(120));
        assert!(
            rt.state.lock().unwrap().enabled,
            "must not auto-disable in clamshell mode"
        );
    }

    #[test]
    fn maybe_fire_in_transit_noop_when_on_ac() {
        // The on-battery guard is the strongest "in transit" signal --
        // a plugged-in laptop with a network drop is at a desk, not
        // in a backpack.
        let (rt, _power, _ps, disp, _dir) = fresh_runtime();
        rt.set_enabled(true, None).unwrap();
        {
            let mut s = rt.state.lock().unwrap();
            s.lid = LidState::Closed;
            s.power = PowerSource::Ac;
            s.network_unreachable_since =
                Some(std::time::Instant::now() - StdDuration::from_secs(300));
        }
        disp.external.store(false, Ordering::SeqCst);
        rt.maybe_fire_in_transit_auto_disable(StdDuration::from_secs(120));
        assert!(rt.state.lock().unwrap().enabled, "must not fire on AC");
    }

    #[test]
    fn maybe_fire_in_transit_noop_when_duration_under_threshold() {
        // Sub-threshold: 30 s elapsed, 120 s required. Must not fire.
        let (rt, _power, _ps, disp, _dir) = fresh_runtime();
        rt.set_enabled(true, None).unwrap();
        {
            let mut s = rt.state.lock().unwrap();
            s.lid = LidState::Closed;
            s.power = PowerSource::Battery { percent: 50 };
            s.network_unreachable_since =
                Some(std::time::Instant::now() - StdDuration::from_secs(30));
        }
        disp.external.store(false, Ordering::SeqCst);
        rt.maybe_fire_in_transit_auto_disable(StdDuration::from_secs(120));
        assert!(
            rt.state.lock().unwrap().enabled,
            "must not fire under threshold"
        );
    }

    #[test]
    fn maybe_fire_in_transit_defers_and_rechecks_when_busy() {
        // Agent-protection case: every in-transit guard matches and the
        // timeout has elapsed, but the machine is busy (a headless agent
        // is working). The detector must NOT auto-disable; instead it
        // defers and arms a recheck (generation advances) so it can fire
        // later if the machine goes idle while still in transit.
        let (rt, _power, _ps, disp, _dir) = fresh_runtime();
        rt.set_enabled(true, None).unwrap();
        rt.set_busy_probe(Arc::new(|| true));
        {
            let mut s = rt.state.lock().unwrap();
            s.lid = LidState::Closed;
            s.power = PowerSource::Battery { percent: 50 };
            s.network_reachable = false;
            s.network_unreachable_since =
                Some(std::time::Instant::now() - StdDuration::from_secs(300));
        }
        disp.external.store(false, Ordering::SeqCst);
        let gen_before = rt.in_transit_generation.load(Ordering::SeqCst);

        rt.maybe_fire_in_transit_auto_disable(StdDuration::from_secs(120));

        assert!(
            rt.state.lock().unwrap().enabled,
            "busy machine must not auto-disable — the agent is working"
        );
        assert!(
            rt.in_transit_generation.load(Ordering::SeqCst) > gen_before,
            "DeferBusy must arm a recheck (generation advances)"
        );
    }
}

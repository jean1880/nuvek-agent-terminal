use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use agent_core::adapter::Driver;
use agent_core::event::{Account, Envelope, Event, ExtraUsage, QuotaWindow};
use agent_core::quota::{agy_account, agy_signed_out, agy_usage};
use gtk4::{gio, glib};
use serde_json::Value;
use tracing::{debug, warn};

use crate::agent_proc::{run_side_full, AGY_TIMEOUT};
use crate::freshness::{
    age_of, freshness, is_due, latest, now_epoch, Freshness, ReadAt, ACCOUNT_TTL,
};
use crate::probe::{join_n, ListenerSet, ProbeTargets};

/// One agent's account and quota windows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub account: Option<Account>,
    pub windows: Vec<QuotaWindow>,
    pub extra: Option<ExtraUsage>,
    pub updated_at: Option<i64>,
    pub signed_out: bool,
    pub read_at: Option<i64>,
    pub refresh_failed: bool,
    pub probing: bool,
}

/// Merges an update into the account and its windows and returns whether anything changed.
pub fn merge(
    snap: &mut Snapshot,
    account: Option<Account>,
    windows: Vec<QuotaWindow>,
    now: i64,
) -> bool {
    let mut changed = false;
    if let Some(account) = account {
        if snap.account.as_ref() != Some(&account) {
            let other = snap
                .account
                .as_ref()
                .is_some_and(|a| a.label != account.label);
            if other && !snap.windows.is_empty() {
                snap.windows.clear();
                snap.updated_at = None;
            }
            if other {
                snap.extra = None;
            }
            snap.account = Some(account);
            changed = true;
        }
        if snap.signed_out {
            snap.signed_out = false;
            changed = true;
        }
    }
    for w in windows {
        match snap
            .windows
            .iter_mut()
            .find(|k| k.group == w.group && k.label == w.label)
        {
            Some(known) if *known != w => {
                *known = w;
                changed = true;
            }
            Some(_) => {}
            None => {
                snap.windows.push(w);
                changed = true;
            }
        }
        snap.updated_at = Some(now);
    }
    changed
}

/// Returns `~/.gemini/google_accounts.json`, from the value of `HOME`.
pub fn google_accounts_path(home: Option<PathBuf>) -> Option<PathBuf> {
    let home = home.filter(|h| h.is_absolute())?;
    Some(home.join(".gemini/google_accounts.json"))
}

fn agy_accounts_path(env: &crate::agent_proc::AgentEnv) -> Option<PathBuf> {
    google_accounts_path(crate::agent_home::effective_home(env))
}

/// The app-wide account and usage of each agent.
pub struct AccountStatus {
    claude: RefCell<Snapshot>,
    agy: RefCell<Snapshot>,
    codex: RefCell<Snapshot>,
    local: RefCell<Snapshot>,
    listeners: ListenerSet,
    read_listeners: ListenerSet,
    refreshing: Cell<bool>,
    tried_at: Cell<ReadAt>,
    forced: RefCell<Vec<Driver>>,
    queued: RefCell<Option<ProbeTargets>>,
}

thread_local! {
    static SHARED: Rc<AccountStatus> = Rc::new(AccountStatus::new());
}

impl AccountStatus {
    pub fn new() -> Self {
        Self {
            claude: RefCell::default(),
            agy: RefCell::default(),
            codex: RefCell::default(),
            local: RefCell::default(),
            listeners: ListenerSet::default(),
            read_listeners: ListenerSet::default(),
            refreshing: Cell::new(false),
            tried_at: Cell::new(ReadAt::default()),
            forced: RefCell::default(),
            queued: RefCell::default(),
        }
    }

    /// Returns the app-wide instance.
    pub fn shared() -> Rc<AccountStatus> {
        SHARED.with(Rc::clone)
    }

    fn slot(&self, driver: Driver) -> &RefCell<Snapshot> {
        match driver {
            Driver::Claude => &self.claude,
            Driver::Agy => &self.agy,
            Driver::Codex => &self.codex,
            Driver::Local => &self.local,
        }
    }

    /// A copy of the agent's current snapshot.
    pub fn snapshot(&self, driver: Driver) -> Snapshot {
        self.slot(driver).borrow().clone()
    }

    /// Calls `f` after every change and returns an id that disconnects it.
    pub fn connect_changed(&self, f: impl Fn() + 'static) -> u64 {
        self.listeners.add(f)
    }

    pub fn disconnect(&self, id: u64) {
        self.listeners.remove(id);
    }

    /// Calls `f` after every successful reading and returns its id.
    pub fn connect_read(&self, f: impl Fn() + 'static) -> u64 {
        self.read_listeners.add(f)
    }

    fn notify(&self) {
        self.listeners.notify();
    }

    fn update(&self, driver: Driver, account: Option<Account>, windows: Vec<QuotaWindow>) {
        self.update_at(driver, account, windows, now_epoch());
    }

    /// Records a successful reading at `now` and notifies listeners.
    fn update_at(
        &self,
        driver: Driver,
        account: Option<Account>,
        windows: Vec<QuotaWindow>,
        now: i64,
    ) {
        let changed = {
            let mut snap = self.slot(driver).borrow_mut();
            let was_fresh = !snap.refresh_failed
                && freshness(age_of(snap.read_at, now), ACCOUNT_TTL) == Freshness::Fresh;
            snap.read_at = Some(now);
            snap.refresh_failed = false;
            merge(&mut snap, account, windows, now) || !was_fresh
        };
        if changed {
            self.notify();
        }
        self.read_listeners.notify();
    }

    /// A probe of `driver` failed: what is shown stays, and says it could not refresh.
    fn probe_failed(&self, driver: Driver) {
        let changed = !std::mem::replace(&mut self.slot(driver).borrow_mut().refresh_failed, true);
        if changed {
            self.notify();
        }
    }

    fn mark_tried(&self, driver: Driver, now: i64) {
        let mut tried = self.tried_at.get();
        tried.set(driver, Some(now));
        self.tried_at.set(tried);
    }

    /// Records whether a probe of `driver` is running.
    pub(crate) fn set_probing(&self, driver: Driver, probing: bool) {
        let changed =
            std::mem::replace(&mut self.slot(driver).borrow_mut().probing, probing) != probing;
        if changed {
            self.notify();
        }
    }

    /// Records that `driver`'s probe ended at `now`.
    fn probe_finished(&self, driver: Driver, now: i64) {
        self.mark_tried(driver, now);
        self.set_probing(driver, false);
    }

    /// Returns whether a background check at `now` should probe `driver`.
    pub fn is_due(&self, driver: Driver, now: i64) -> bool {
        if self.is_rechecking(driver) {
            return true;
        }
        let last = latest(
            self.slot(driver).borrow().read_at,
            self.tried_at.get().get(driver),
        );
        is_due(last, now, ACCOUNT_TTL)
    }

    /// Records whether `driver` says no one is signed in.
    pub fn set_signed_out(&self, driver: Driver, signed_out: bool) {
        let changed = {
            let mut snap = self.slot(driver).borrow_mut();
            if snap.signed_out == signed_out {
                false
            } else {
                snap.signed_out = signed_out;
                if signed_out {
                    snap.account = None;
                    snap.windows.clear();
                    snap.extra = None;
                }
                true
            }
        };
        if changed {
            self.notify();
        }
    }

    /// Marks `driver` for probing again after the user signed in.
    pub fn recheck(&self, driver: Driver) {
        let mut forced = self.forced.borrow_mut();
        if !forced.contains(&driver) {
            forced.push(driver);
        }
    }

    /// Whether a check the user asked for is still waiting for its probe.
    pub fn is_rechecking(&self, driver: Driver) -> bool {
        self.forced.borrow().contains(&driver)
    }

    /// Whether `driver` is known to have no one signed in.
    pub fn is_signed_out(&self, driver: Driver) -> bool {
        self.slot(driver).borrow().signed_out
    }

    /// Ingests an envelope from `driver`'s thread.
    pub fn observe(&self, driver: Driver, envelope: &Envelope) {
        match &envelope.event {
            Event::QuotaUpdated { account, windows } => {
                self.update(driver, account.clone(), windows.clone());
            }
            Event::ExtraUsageUpdated { extra } => self.set_extra(driver, extra.clone()),
            _ => {}
        }
    }

    /// Records the plan's extra usage as `driver` last reported it.
    pub fn set_extra(&self, driver: Driver, extra: ExtraUsage) {
        let changed = {
            let mut snap = self.slot(driver).borrow_mut();
            let changed = snap.extra.as_ref() != Some(&extra);
            snap.extra = Some(extra);
            changed
        };
        if changed {
            self.notify();
        }
    }

    /// Probes every agent in the background and returns at once.
    pub fn refresh(self: &Rc<Self>, targets: &ProbeTargets) {
        if self.refreshing.replace(true) {
            debug!("account status refresh already running; queued another");
            *self.queued.borrow_mut() = Some(targets.clone());
            return;
        }
        self.run(targets, |_| true);
    }

    /// Probes only the agents that are due at `now`.
    pub fn refresh_if_due(self: &Rc<Self>, targets: &ProbeTargets, now: i64) {
        if self.refreshing.get() {
            debug!("account status refresh already running");
            return;
        }
        let due: Vec<Driver> = Driver::ALL
            .into_iter()
            .filter(|d| self.is_due(*d, now))
            .collect();
        if due
            .iter()
            .all(|d| !self.probeable(*d) || targets.get(*d).is_none())
        {
            return;
        }
        self.refreshing.set(true);
        self.run(targets, |d| due.contains(&d));
    }

    /// Probes the agents whose last reading or attempt is at least `floor` seconds old.
    pub fn refresh_if_older_than(
        self: &Rc<Self>,
        targets: &ProbeTargets,
        floor: i64,
        now: i64,
    ) -> Vec<Driver> {
        let in_flight: Vec<Driver> = Driver::ALL
            .into_iter()
            .filter(|d| targets.get(*d).is_some() && self.slot(*d).borrow().probing)
            .collect();
        let jobs = self.jobs(targets, |d| {
            let last = latest(self.slot(d).borrow().read_at, self.tried_at.get().get(d));
            is_due(last, now, floor.saturating_add(crate::freshness::DUE_SLACK))
        });
        let mut waiting: Vec<Driver> = jobs.iter().map(|(d, _)| *d).collect();
        waiting.extend(in_flight);
        if !jobs.is_empty() {
            self.spawn_probes(jobs, Rc::new(|| {}));
        }
        waiting
    }

    /// Refreshes stale agents, then waits until their probes end or `timeout`.
    pub async fn refresh_and_wait(
        self: &Rc<Self>,
        targets: &ProbeTargets,
        floor: i64,
        now: i64,
        timeout: std::time::Duration,
    ) {
        let waiting = self.refresh_if_older_than(targets, floor, now);
        let done = {
            let me = Rc::downgrade(self);
            move || {
                me.upgrade()
                    .is_none_or(|st| waiting.iter().all(|d| !st.slot(*d).borrow().probing))
            }
        };
        if done() {
            return;
        }
        let (send, answer) = tokio::sync::oneshot::channel::<()>();
        let send = RefCell::new(Some(send));
        let id = self.connect_changed(move || {
            if done() {
                if let Some(send) = send.borrow_mut().take() {
                    let _ = send.send(());
                }
            }
        });
        /// Disconnects the listener however the wait ends.
        struct Listening(std::rc::Weak<AccountStatus>, u64);
        impl Drop for Listening {
            fn drop(&mut self) {
                if let Some(st) = self.0.upgrade() {
                    st.disconnect(self.1);
                }
            }
        }
        let _listening = Listening(Rc::downgrade(self), id);
        if glib::future_with_timeout(timeout, answer).await.is_err() {
            debug!("usage refresh still running after the wait");
        }
    }

    /// Returns whether `driver` may be probed.
    fn probeable(&self, driver: Driver) -> bool {
        !(driver == Driver::Agy && self.is_signed_out(driver) && !self.is_rechecking(driver))
    }

    /// Returns the probes to start for the agents `wanted` accepts.
    fn jobs(
        &self,
        targets: &ProbeTargets,
        wanted: impl Fn(Driver) -> bool,
    ) -> Vec<(Driver, crate::probe::ProbeTarget)> {
        Driver::ALL
            .into_iter()
            .filter(|d| self.probeable(*d) && wanted(*d) && !self.slot(*d).borrow().probing)
            .filter(|d| targets.provider(*d).is_none())
            .filter_map(|d| targets.get(d).map(|t| (d, t.clone())))
            .collect()
    }

    /// Probes the agents with a target that `wanted` accepts.
    fn run(self: &Rc<Self>, targets: &ProbeTargets, wanted: impl Fn(Driver) -> bool) {
        let jobs = self.jobs(targets, wanted);
        self.forced
            .borrow_mut()
            .retain(|d| !jobs.iter().any(|(j, _)| j == d));
        if jobs.is_empty() {
            self.refreshing.set(false);
            return;
        }
        let finish = {
            let me = self.clone();
            join_n(jobs.len(), move || {
                me.refreshing.set(false);
                let again = me.queued.borrow_mut().take();
                if let Some(targets) = again {
                    me.refresh(&targets);
                }
            })
        };
        self.spawn_probes(jobs, finish);
    }

    /// Starts `jobs` and runs `finish` as each ends.
    fn spawn_probes(
        self: &Rc<Self>,
        jobs: Vec<(Driver, crate::probe::ProbeTarget)>,
        finish: Rc<dyn Fn()>,
    ) {
        for (driver, _) in &jobs {
            self.slot(*driver).borrow_mut().probing = true;
        }
        self.notify();
        for (driver, target) in jobs {
            let (me, done) = (self.clone(), finish.clone());
            match driver {
                Driver::Claude | Driver::Codex => {
                    crate::probe::read_shared(driver, &target, move |result| {
                        match result {
                            Ok(reading) => {
                                me.set_signed_out(driver, reading.signed_out);
                                me.update(driver, reading.account.clone(), reading.windows.clone());
                                if let Some(extra) = reading.extra.clone() {
                                    me.set_extra(driver, extra);
                                }
                            }
                            Err(_) => me.probe_failed(driver),
                        }
                        me.probe_finished(driver, now_epoch());
                        done();
                    });
                }
                Driver::Local => {
                    me.probe_finished(driver, now_epoch());
                    done();
                }
                Driver::Agy => {
                    let target = target.clone();
                    glib::spawn_future_local(async move {
                        let side = run_side_full(
                            vec![
                                target.program,
                                "-p".to_owned(),
                                "/usage".to_owned(),
                                "--output-format".to_owned(),
                                "json".to_owned(),
                            ],
                            None,
                            &target.env,
                            AGY_TIMEOUT,
                        )
                        .await;
                        let (out, ok) = (side.stdout, side.ok);
                        if agy_signed_out(&side.stderr) || agy_signed_out(&out) {
                            warn!("agy is not signed in");
                            me.set_signed_out(Driver::Agy, true);
                            me.probe_finished(Driver::Agy, now_epoch());
                            done();
                            return;
                        }
                        if !ok {
                            warn!("agy /usage failed or timed out");
                            me.probe_failed(Driver::Agy);
                            me.probe_finished(Driver::Agy, now_epoch());
                            done();
                            return;
                        }
                        let windows = serde_json::from_str::<Value>(out.trim())
                            .map(|v| agy_usage(&v))
                            .unwrap_or_default();
                        me.set_signed_out(Driver::Agy, false);
                        let account = match agy_accounts_path(&target.env) {
                            Some(path) => {
                                gio::spawn_blocking(move || std::fs::read_to_string(path))
                                    .await
                                    .ok()
                                    .and_then(Result::ok)
                                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                                    .and_then(|v| agy_account(&v))
                            }
                            None => None,
                        };
                        me.update(Driver::Agy, account, windows);
                        me.probe_finished(Driver::Agy, now_epoch());
                        done();
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(group: Option<&str>, label: &str, used: f64) -> QuotaWindow {
        QuotaWindow {
            group: group.map(str::to_owned),
            label: label.into(),
            used,
            resets_at: None,
        }
    }

    fn acct(label: &str) -> Account {
        Account {
            label: label.into(),
            plan: None,
            provider: None,
        }
    }

    /// Tests that signed-out state follows what the agent reports.
    #[test]
    fn signed_out_follows_what_the_agent_reports() {
        let status = AccountStatus::new();
        status.update(
            Driver::Codex,
            Some(acct("a")),
            vec![win(None, "5-hour", 0.5)],
        );
        status.set_signed_out(Driver::Codex, true);
        let snap = status.snapshot(Driver::Codex);
        assert!(snap.signed_out);
        assert_eq!(snap.account, None, "not the old login's account");
        assert!(snap.windows.is_empty());
        assert!(!status.is_signed_out(Driver::Claude), "per agent");

        status.update(Driver::Codex, Some(acct("b")), vec![]);
        assert!(
            !status.is_signed_out(Driver::Codex),
            "an account means signed in"
        );

        status.set_signed_out(Driver::Codex, true);
        assert!(!status.is_rechecking(Driver::Codex));
        status.recheck(Driver::Codex);
        assert!(
            status.is_signed_out(Driver::Codex),
            "nothing has checked yet"
        );
        assert!(status.is_rechecking(Driver::Codex));
        assert!(!status.is_rechecking(Driver::Claude), "per agent");
    }

    #[test]
    fn merge_keeps_the_account_when_the_update_has_none() {
        let mut s = Snapshot::default();
        assert!(merge(&mut s, Some(acct("a")), vec![], 1));
        assert!(!merge(&mut s, None, vec![], 2));
        assert_eq!(s.account, Some(acct("a")));
        assert_eq!(s.updated_at, None, "no window yet");
        assert!(!merge(&mut s, Some(acct("a")), vec![], 3), "same account");
        assert!(merge(&mut s, Some(acct("b")), vec![], 4));
    }

    #[test]
    fn merge_drops_the_old_accounts_windows_when_the_account_changes() {
        let mut s = Snapshot::default();
        assert!(merge(
            &mut s,
            Some(acct("a")),
            vec![win(None, "5-hour", 0.9), win(None, "Weekly", 0.5)],
            1
        ));
        assert!(!merge(&mut s, Some(acct("a")), vec![], 2));
        assert_eq!(s.windows.len(), 2);
        assert!(merge(
            &mut s,
            Some(acct("b")),
            vec![win(None, "5-hour", 0.1)],
            3
        ));
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.windows[0].used, 0.1);
        let mut upgraded = acct("b");
        upgraded.plan = Some("Max".into());
        assert!(merge(&mut s, Some(upgraded.clone()), vec![], 4));
        assert_eq!(s.account, Some(upgraded));
        assert_eq!(s.windows.len(), 1);
        let mut first = Snapshot::default();
        merge(&mut first, None, vec![win(None, "Weekly", 0.4)], 1);
        merge(&mut first, Some(acct("a")), vec![], 2);
        assert_eq!(first.windows.len(), 1);
    }

    #[test]
    fn merge_matches_windows_by_group_and_label() {
        let mut s = Snapshot::default();
        assert!(merge(
            &mut s,
            None,
            vec![win(None, "5-hour", 0.1), win(None, "Weekly", 0.4)],
            10
        ));
        assert!(merge(
            &mut s,
            None,
            vec![win(None, "Weekly (Fable)", 0.0)],
            11
        ));
        assert!(merge(&mut s, None, vec![win(None, "5-hour", 0.2)], 12));
        assert_eq!(s.windows.len(), 3);
        assert_eq!(s.windows[0].used, 0.2);
        assert_eq!(s.windows[1].used, 0.4);
        assert_eq!(s.updated_at, Some(12));
        assert!(!merge(&mut s, None, vec![win(None, "5-hour", 0.2)], 13));
        assert_eq!(s.updated_at, Some(13));
        assert!(merge(
            &mut s,
            None,
            vec![win(Some("Gemini"), "5-hour", 0.9)],
            14
        ));
        assert_eq!(s.windows.len(), 4);
        assert!(s
            .windows
            .iter()
            .any(|w| w.group.as_deref() == Some("Gemini") && w.used == 0.9));
    }

    #[test]
    fn observe_routes_by_driver_and_notifies_on_change_only() {
        let st = AccountStatus::new();
        let hits = Rc::new(Cell::new(0));
        let h = hits.clone();
        st.connect_changed(move || h.set(h.get() + 1));
        let quota = |used| {
            Envelope::new(Event::QuotaUpdated {
                account: None,
                windows: vec![win(None, "Weekly", used)],
            })
        };
        st.observe(Driver::Agy, &quota(0.3));
        st.observe(Driver::Agy, &quota(0.3));
        st.observe(Driver::Claude, &quota(0.5));
        st.observe(
            Driver::Claude,
            &Envelope::new(Event::Notice { text: "x".into() }),
        );
        assert_eq!(hits.get(), 2);
        st.observe(Driver::Codex, &quota(0.7));
        assert_eq!(st.snapshot(Driver::Codex).windows[0].used, 0.7);
        assert_eq!(st.snapshot(Driver::Agy).windows[0].used, 0.3);
        assert_eq!(st.snapshot(Driver::Claude).windows[0].used, 0.5);
    }

    /// Tests that a thread's extra usage is kept beside its account's windows.
    #[test]
    fn extra_usage_is_kept_beside_the_windows_of_its_account() {
        let st = AccountStatus::new();
        let hits = Rc::new(Cell::new(0));
        let h = hits.clone();
        st.connect_changed(move || h.set(h.get() + 1));
        let extra = ExtraUsage {
            enabled: true,
            used: 2.5,
            limit: Some(40.0),
            currency: Some("USD".into()),
        };
        st.update(
            Driver::Claude,
            Some(acct("a")),
            vec![win(None, "5-hour", 0.1)],
        );
        let before = hits.get();
        let env = Envelope::new(Event::ExtraUsageUpdated {
            extra: extra.clone(),
        });
        st.observe(Driver::Claude, &env);
        st.observe(Driver::Claude, &env);
        assert_eq!(hits.get(), before + 1, "told once, on the change");
        let snap = st.snapshot(Driver::Claude);
        assert_eq!(snap.extra, Some(extra.clone()));
        assert_eq!(snap.windows.len(), 1, "the windows stay");
        st.update(Driver::Claude, Some(acct("b")), vec![]);
        assert_eq!(st.snapshot(Driver::Claude).extra, None, "another account's");
        st.set_extra(Driver::Claude, extra);
        st.set_signed_out(Driver::Claude, true);
        assert_eq!(st.snapshot(Driver::Claude).extra, None);
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn an_agent_is_due_by_its_clock_and_a_live_update_restarts_it() {
        use crate::freshness::DUE_SLACK;
        let st = AccountStatus::new();
        assert!(st.is_due(Driver::Claude, NOW), "never read");
        st.update_at(Driver::Claude, None, vec![win(None, "5-hour", 0.1)], NOW);
        assert!(!st.is_due(Driver::Claude, NOW + 60));
        assert!(!st.is_due(Driver::Claude, NOW + ACCOUNT_TTL - DUE_SLACK - 1));
        assert!(st.is_due(Driver::Claude, NOW + ACCOUNT_TTL));
        st.update_at(
            Driver::Claude,
            None,
            vec![win(None, "5-hour", 0.2)],
            NOW + 500,
        );
        assert!(!st.is_due(Driver::Claude, NOW + ACCOUNT_TTL));
        st.observe(
            Driver::Agy,
            &Envelope::new(Event::QuotaUpdated {
                account: None,
                windows: vec![win(None, "Weekly", 0.3)],
            }),
        );
        assert!(!st.is_due(Driver::Agy, now_epoch() + ACCOUNT_TTL - DUE_SLACK - 5));
        st.mark_tried(Driver::Codex, NOW);
        st.probe_failed(Driver::Codex);
        assert!(!st.is_due(Driver::Codex, NOW + 60));
        assert!(st.snapshot(Driver::Codex).refresh_failed);
        assert!(st.is_due(Driver::Claude, NOW - 3600));
        st.recheck(Driver::Claude);
        assert!(st.is_due(Driver::Claude, NOW + 60));
    }

    #[test]
    fn freshness_follows_the_last_success_not_the_last_attempt() {
        use crate::freshness::{age_of, freshness, Freshness};
        let st = AccountStatus::new();
        st.update_at(Driver::Claude, None, vec![win(None, "5-hour", 0.1)], NOW);
        st.mark_tried(Driver::Claude, NOW + 3 * ACCOUNT_TTL);
        st.probe_failed(Driver::Claude);
        let snap = st.snapshot(Driver::Claude);
        assert_eq!(snap.read_at, Some(NOW));
        assert_eq!(
            freshness(age_of(snap.read_at, NOW + 3 * ACCOUNT_TTL), ACCOUNT_TTL),
            Freshness::Aging
        );
        st.update_at(Driver::Claude, None, vec![], NOW + 4 * ACCOUNT_TTL);
        assert!(!st.snapshot(Driver::Claude).refresh_failed);
    }

    /// Fake agents that leave a mark each time one is started.
    fn marking_targets(dir: &std::path::Path) -> (ProbeTargets, std::path::PathBuf) {
        let (target, mark) = crate::probe::fixtures::marking_target(dir);
        let targets = ProbeTargets::new(
            Driver::ALL
                .into_iter()
                .map(|d| (d, target.clone()))
                .collect(),
        );
        (targets, mark)
    }

    #[test]
    fn a_check_with_fresh_readings_spawns_nothing() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().unwrap();
        let (targets, mark) = marking_targets(dir.path());
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            let now = now_epoch();
            for d in Driver::ALL {
                st.update_at(d, None, vec![win(None, "5-hour", 0.1)], now);
            }
            st.refresh_if_due(&targets, now + 60);
            assert!(!st.refreshing.get(), "no probe started");
            pump_until(ctx, 1, || false);
            assert!(!mark.exists(), "focus with fresh data spawned an agent");
        });
    }

    #[test]
    fn a_signed_out_agy_is_never_probed_by_a_clock_only_by_check_again() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().unwrap();
        let (all, mark) = marking_targets(dir.path());
        let agy_only = ProbeTargets::new(vec![(
            Driver::Agy,
            all.get(Driver::Agy).cloned().expect("agy target"),
        )]);
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            st.set_signed_out(Driver::Agy, true);
            st.refresh_if_due(&agy_only, NOW + 100 * ACCOUNT_TTL);
            assert!(!st.refreshing.get());
            pump_until(ctx, 1, || false);
            assert!(!mark.exists(), "a signed-out agy was probed by a clock");
            st.recheck(Driver::Agy);
            st.refresh_if_due(&agy_only, NOW);
            assert!(st.refreshing.get());
            assert!(pump_until(ctx, 30, || !st.refreshing.get()));
            assert!(mark.exists());
            assert!(!st.is_rechecking(Driver::Agy), "answered");
        });
    }

    /// Tests that an agent is loading only while its probe runs.
    #[test]
    fn an_agent_is_loading_only_while_its_probe_runs() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().unwrap();
        let (all, _mark) = marking_targets(dir.path());
        let claude_only = ProbeTargets::new(vec![(
            Driver::Claude,
            all.get(Driver::Claude).cloned().expect("claude target"),
        )]);
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            let seen = Rc::new(Cell::new(false));
            let (s, w) = (seen.clone(), Rc::downgrade(&st));
            st.connect_changed(move || {
                if w.upgrade()
                    .is_some_and(|st| st.snapshot(Driver::Claude).probing)
                {
                    s.set(true);
                }
            });
            st.refresh(&claude_only);
            assert!(st.snapshot(Driver::Claude).probing);
            assert!(seen.get(), "the indicator was told");
            assert!(!st.snapshot(Driver::Codex).probing, "no target, no probe");
            assert!(pump_until(ctx, 30, || !st.refreshing.get()));
            let snap = st.snapshot(Driver::Claude);
            assert!(!snap.probing, "the failed probe ended it");
            assert!(snap.refresh_failed);
        });
    }

    /// Tests that an on-demand refresh has a floor and never opens agy's login.
    #[test]
    fn an_on_demand_refresh_has_a_floor_and_never_opens_agy_login() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().unwrap();
        let (all, mark) = marking_targets(dir.path());
        let claude_only = ProbeTargets::new(vec![(
            Driver::Claude,
            all.get(Driver::Claude).cloned().expect("claude target"),
        )]);
        let starts = || {
            std::fs::read_to_string(&mark)
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            let now = now_epoch();
            st.update_at(
                Driver::Claude,
                None,
                vec![win(None, "5-hour", 0.1)],
                now - 30,
            );
            assert!(st.refresh_if_older_than(&claude_only, 60, now).is_empty());
            pump_until(ctx, 1, || false);
            assert_eq!(starts(), 0);
            assert_eq!(
                st.refresh_if_older_than(&claude_only, 60, now + 31),
                vec![Driver::Claude]
            );
            assert!(pump_until(ctx, 30, || !st.snapshot(Driver::Claude).probing));
            pump_until(ctx, 10, || starts() >= 2);
            let probed = starts();
            assert!(probed >= 1);
            assert!(st.snapshot(Driver::Claude).refresh_failed);
            let again = now_epoch();
            assert!(st.refresh_if_older_than(&claude_only, 60, again).is_empty());
            pump_until(ctx, 1, || false);
            assert_eq!(
                starts(),
                probed,
                "a failing probe was restarted inside the floor"
            );

            let agy_only = ProbeTargets::new(vec![(
                Driver::Agy,
                all.get(Driver::Agy).cloned().expect("agy target"),
            )]);
            st.set_signed_out(Driver::Agy, true);
            assert!(st
                .refresh_if_older_than(&agy_only, 60, again + 100 * ACCOUNT_TTL)
                .is_empty());
            assert!(!st.is_rechecking(Driver::Agy));
            pump_until(ctx, 1, || false);
            assert_eq!(starts(), probed, "a signed-out agy was probed");
        });
    }

    /// Tests that waiting for a refresh removes its listener.
    #[test]
    fn waiting_for_a_refresh_removes_its_listener() {
        use crate::testutil::in_loop;
        let dir = tempfile::tempdir().unwrap();
        let (all, _mark) = marking_targets(dir.path());
        let claude_only = ProbeTargets::new(vec![(
            Driver::Claude,
            all.get(Driver::Claude).cloned().expect("claude target"),
        )]);
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            let before = st.listeners.len();
            ctx.block_on(st.refresh_and_wait(
                &claude_only,
                60,
                now_epoch(),
                std::time::Duration::from_secs(30),
            ));
            assert!(!st.snapshot(Driver::Claude).probing, "waited for the probe");
            assert_eq!(st.listeners.len(), before);
            ctx.block_on(st.refresh_and_wait(
                &claude_only,
                60,
                now_epoch(),
                std::time::Duration::from_secs(30),
            ));
            assert_eq!(st.listeners.len(), before);
            let slow_dir = tempfile::tempdir().unwrap();
            let slow = crate::probe::ProbeTarget {
                program: crate::claude_probe::tests::fake_claude(slow_dir.path(), "sleep 5"),
                env: crate::agent_proc::AgentEnv::default(),
            };
            let st2 = Rc::new(AccountStatus::new());
            ctx.block_on(st2.refresh_and_wait(
                &ProbeTargets::new(vec![(Driver::Claude, slow)]),
                60,
                now_epoch(),
                std::time::Duration::from_millis(50),
            ));
            assert_eq!(st2.listeners.len(), 0);
            assert!(st2.snapshot(Driver::Claude).probing, "left to finish");
            let slow_dir3 = tempfile::tempdir().unwrap();
            let slow3 = crate::probe::ProbeTarget {
                program: crate::claude_probe::tests::fake_claude(slow_dir3.path(), "sleep 5"),
                env: crate::agent_proc::AgentEnv::default(),
            };
            let st3 = Rc::new(AccountStatus::new());
            let seen = Rc::new(Cell::new(0usize));
            {
                let (st3, seen) = (st3.clone(), seen.clone());
                glib::spawn_future_local(async move {
                    glib::timeout_future(std::time::Duration::from_millis(20)).await;
                    seen.set(st3.listeners.len());
                });
            }
            let targets3 = ProbeTargets::new(vec![(Driver::Claude, slow3)]);
            let outcome = ctx.block_on(glib::future_with_timeout(
                std::time::Duration::from_millis(200),
                st3.refresh_and_wait(
                    &targets3,
                    60,
                    now_epoch(),
                    std::time::Duration::from_secs(30),
                ),
            ));
            assert!(outcome.is_err(), "the caller gave up first");
            assert_eq!(seen.get(), 1, "the wait was listening when dropped");
            assert_eq!(st3.listeners.len(), 0, "dropping the wait disconnected it");
            assert!(st3.snapshot(Driver::Claude).probing, "left to finish");
        });
    }

    /// Tests that an on-demand refresh is decided per agent.
    #[test]
    fn an_on_demand_refresh_is_decided_per_agent() {
        use crate::testutil::{in_loop, pump_until};
        let slow_dir = tempfile::tempdir().unwrap();
        let slow = crate::probe::ProbeTarget {
            program: crate::claude_probe::tests::fake_claude(slow_dir.path(), "sleep 3"),
            env: crate::agent_proc::AgentEnv::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (all, _mark) = marking_targets(dir.path());
        let both = ProbeTargets::new(vec![
            (Driver::Claude, slow),
            (
                Driver::Codex,
                all.get(Driver::Codex).cloned().expect("codex target"),
            ),
        ]);
        in_loop(|ctx| {
            let st = Rc::new(AccountStatus::new());
            let now = now_epoch();
            st.update_at(
                Driver::Codex,
                None,
                vec![win(None, "5-hour", 0.1)],
                now - 90,
            );
            st.mark_tried(Driver::Codex, now);
            st.refresh_if_due(&both, now);
            assert!(st.refreshing.get() && st.snapshot(Driver::Claude).probing);
            let waiting = st.refresh_if_older_than(&both, 60, now + 61);
            assert!(waiting.contains(&Driver::Codex) && waiting.contains(&Driver::Claude));
            assert!(st.snapshot(Driver::Codex).probing, "started");
            assert!(pump_until(ctx, 30, || !st.snapshot(Driver::Codex).probing));
            assert!(pump_until(ctx, 30, || !st.refreshing.get()));
        });
    }

    /// Tests that a reading that changes nothing still reaches the read listeners.
    #[test]
    fn a_reading_that_changes_nothing_still_reaches_the_read_listeners() {
        let st = AccountStatus::new();
        let (changed, read) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (c, r) = (changed.clone(), read.clone());
        st.connect_changed(move || c.set(c.get() + 1));
        st.connect_read(move || r.set(r.get() + 1));
        st.update_at(Driver::Claude, None, vec![win(None, "5-hour", 0.1)], NOW);
        assert_eq!((changed.get(), read.get()), (1, 1));
        st.update_at(
            Driver::Claude,
            None,
            vec![win(None, "5-hour", 0.1)],
            NOW + 120,
        );
        assert_eq!(changed.get(), 1, "no repaint for the same data while fresh");
        assert_eq!(read.get(), 2);
        assert_eq!(st.snapshot(Driver::Claude).read_at, Some(NOW + 120));
    }

    /// Tests that an agent on a model server is never probed for its vendor account.
    #[test]
    fn an_agent_on_a_model_server_is_never_probed_for_its_vendor_account() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let target = crate::probe::ProbeTarget {
            program: "/bin/true".into(),
            env: Default::default(),
        };
        let targets = ProbeTargets::new(vec![
            (Driver::Claude, target.clone()),
            (Driver::Codex, target),
        ])
        .with_providers(vec![(
            Driver::Codex,
            ModelProvider::new(ProviderKind::Ollama).into(),
            crate::probe::ProviderKey::default(),
        )]);
        let jobs: Vec<Driver> = AccountStatus::new()
            .jobs(&targets, |_| true)
            .into_iter()
            .map(|(d, _)| d)
            .collect();
        assert_eq!(jobs, vec![Driver::Claude]);
    }

    #[test]
    fn accounts_file_lives_under_the_home() {
        assert_eq!(
            google_accounts_path(Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.gemini/google_accounts.json"))
        );
        assert_eq!(google_accounts_path(Some("rel".into())), None);
        assert_eq!(google_accounts_path(None), None);
    }

    #[test]
    fn agy_account_is_read_from_the_profile_home() {
        let profile = tempfile::tempdir().expect("profile home");
        let path = profile.path().join(".gemini/google_accounts.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let json = serde_json::json!({"active": "profile@example.test"});
        std::fs::write(&path, json.to_string()).expect("account");
        let env = crate::agent_proc::AgentEnv {
            env: vec![("HOME".into(), profile.path().to_string_lossy().into_owned())],
            unset: vec!["HOME".into()],
        };
        let found = agy_accounts_path(&env).expect("path");
        assert_eq!(found, path, "never read the app's account file");
        let value = serde_json::from_str::<Value>(&std::fs::read_to_string(found).expect("read"))
            .expect("json");
        let account = agy_account(&value).expect("account");
        assert_eq!(account.label, "profile@example.test");
        assert_eq!(
            agy_accounts_path(&crate::agent_proc::AgentEnv {
                env: vec![],
                unset: vec!["HOME".into()],
            }),
            None
        );
    }
}

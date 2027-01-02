use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_core::adapter::{Driver, Mode};
use agent_core::event::{Envelope, Event};
use gtk4::glib;
use tracing::{info, warn};

use super::{Inner, PendingStart, QueuedPrompt};
use crate::agent_proc::{AgentEnv, SpawnSpec};

pub const LOCKED_NOTICE: &str = "This thread's agent runs in the system lock: it can write only \
    in the project folder and its own session records, and open web connections only to port 443. \
    It cannot commit: do that in the Changes panel. Settings says what the lock does not stop.";
pub const ASKS_NOTICE: &str = "This thread asks before every command.";
pub const ASKS_REFUSES_MODE: &str = "The system lock could not start for this thread, so it asks \
    before every command and that mode is not available. Fix what stopped the lock, or turn the \
    lock off in Settings, then start the agent again.";

const AGREES_WITHIN: Duration = Duration::from_secs(60);

static LOCK_ENABLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static TEST_LOCK: Cell<Option<bool>> = const { Cell::new(None) };
    static TEST_HELPER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Sets whether new Claude processes start in the system lock.
pub fn set_agent_lock_enabled(on: bool) {
    LOCK_ENABLED.store(on, Ordering::Relaxed);
}

/// Returns whether new Claude processes start in the system lock.
pub fn agent_lock_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_LOCK.with(Cell::get) {
        return on;
    }
    LOCK_ENABLED.load(Ordering::Relaxed)
}

/// Turns the lock on for this test thread with `helper` as the program inside it.
#[cfg(test)]
pub(crate) struct LockGuard;

#[cfg(test)]
impl LockGuard {
    pub fn on(helper: PathBuf) -> Self {
        TEST_LOCK.with(|lock| lock.set(Some(true)));
        TEST_HELPER.with(|path| path.replace(Some(helper)));
        Self
    }

    pub fn set(&self, on: bool) {
        TEST_LOCK.with(|lock| lock.set(Some(on)));
    }
}

#[cfg(test)]
impl Drop for LockGuard {
    fn drop(&mut self) {
        TEST_LOCK.with(|lock| lock.set(None));
        TEST_HELPER.with(|path| path.replace(None));
    }
}

/// How the next process of a thread is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hold {
    Free,
    Locked,
    Asking,
}

/// What a thread knows of its agent's lock.
#[derive(Default)]
pub(super) struct LockState {
    asks: Cell<bool>,
    refused: Cell<bool>,
    told: RefCell<Option<String>>,
    patience: Cell<Option<Duration>>,
}

impl LockState {
    /// Returns whether the thread asks before every command because its lock could not start.
    pub(super) fn asks(&self) -> bool {
        self.asks.get()
    }

    /// Changes how long the agent has to agree to ask.
    #[cfg(test)]
    pub(super) fn set_patience(&self, span: Duration) {
        self.patience.set(Some(span));
    }
}

/// Returns the program that finishes the lock from the inside.
fn helper() -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(path) = TEST_HELPER.with(|path| path.borrow().clone()) {
        return Ok(path);
    }
    std::env::current_exe()
        .ok()
        .filter(|path| path.is_file())
        .ok_or_else(|| "the app was updated while it ran; restart it".to_owned())
}

/// The program a locked agent could not have changed, and the `PATH` without the folders it could.
struct Checked {
    path: String,
    search: String,
}

impl Checked {
    /// Makes a start run exactly this program.
    fn bind(self, spec: &mut SpawnSpec) {
        if let Some(program) = spec.argv.first_mut() {
            *program = self.path;
        }
        spec.env.push(("PATH".to_owned(), self.search));
    }
}

/// Why a lock could not be built.
#[cfg(target_os = "linux")]
enum Refusal {
    SignInEnds,
    Other(String),
}

#[cfg(target_os = "linux")]
impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

/// Everything a lock is built from, gathered on the main thread.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Wanted {
    argv: Vec<String>,
    folder: PathBuf,
    helper: PathBuf,
    copies: PathBuf,
    environ: crate::agent_proc::Environ,
}

#[cfg(target_os = "linux")]
impl Wanted {
    /// Returns a variable of the process to start, if it is set to something.
    fn variable(&self, name: &str) -> Option<&str> {
        let found = self.environ.iter().rev().find(|(key, _)| key == name);
        found.and_then(|(_, value)| value.to_str().filter(|v| !v.is_empty()))
    }

    /// Writes the private copies and proves the lock holds, blocking.
    fn build(&self) -> Result<(Vec<String>, crate::agent_proc::Holds), Refusal> {
        const LEAST_SIGN_IN_MS: i64 = 5 * 60 * 1_000;
        use agent_core::agent_lock::{
            claude_settings, claude_sign_in, claude_state, sign_in_variable, state_holds_key,
        };
        use agent_kit::agent_lock::{check, prepare, Request, SETTINGS_FILE, SIGN_IN_FILE};
        let home = self.variable("HOME").map(PathBuf::from);
        let home = home.ok_or_else(|| "there is no home folder ($HOME)".to_owned())?;
        let own_config = self.variable("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        let state_file = own_config.as_ref().unwrap_or(&home).join(".claude.json");
        let config = own_config.unwrap_or_else(|| home.join(".claude"));
        let copy = |text: &str| crate::agent_proc::write_private_copy(&self.copies, text);
        let gone = || "a private copy is gone".to_owned();
        let read = |path: &std::path::Path| match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} could not be read: {e}", path.display())),
        };
        let by_variable = sign_in_variable(|name| self.variable(name).map(str::to_owned)).is_some();
        let state = read(&state_file)?.unwrap_or_else(|| "{}".to_owned());
        let sign_in = match read(&config.join(SIGN_IN_FILE))? {
            _ if by_variable => None,
            None if state_holds_key(&state) => {
                return Err(
                    "Claude signs in with an API key it keeps in its own state file; \
                     give the key to the profile as ANTHROPIC_API_KEY instead"
                        .to_owned()
                        .into(),
                )
            }
            Some(text) => {
                let sign_in = claude_sign_in(&text).map_err(str::to_owned)?;
                let now = glib::real_time() / 1_000;
                if sign_in
                    .expires_at_ms
                    .is_some_and(|ends| ends < now + LEAST_SIGN_IN_MS)
                {
                    return Err(Refusal::SignInEnds);
                }
                Some(copy(&sign_in.text)?)
            }
            None => None,
        };
        let settings = match read(&config.join(SETTINGS_FILE))? {
            Some(text) => Some(copy(&claude_settings(&text)?)?),
            None => None,
        };
        let folder = std::fs::canonicalize(&self.folder).unwrap_or_else(|_| self.folder.clone());
        let state = claude_state(&state, &folder.to_string_lossy()).map_err(str::to_owned)?;
        let (state, empty) = (copy(&state)?, copy("")?);
        let (plan, names) = prepare(&Request {
            folder: &self.folder,
            home: &home,
            config: &config,
            state_file: &state_file,
            helper: &self.helper,
            empty: empty.path().ok_or_else(gone)?,
            sign_in_copy: sign_in.as_ref().and_then(|copy| copy.path()),
            settings_copy: settings.as_ref().and_then(|copy| copy.path()),
            state_copy: state.path().ok_or_else(gone)?,
        })?;
        check(&plan, &self.argv, &self.environ)?;
        let copies = [Some(state), Some(empty), sign_in, settings];
        let holds = crate::agent_proc::Holds {
            copies: copies.into_iter().flatten().collect(),
            names: Some(std::sync::Arc::new(names)),
        };
        Ok((plan.argv(&self.argv, false), holds))
    }

    /// Returns the program to start, unless a locked agent could have changed it, blocking.
    fn program(&self) -> Result<agent_kit::agent_lock::Program, String> {
        let home = PathBuf::from(self.variable("HOME").unwrap_or_default());
        let config = self.variable("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        let config = config.unwrap_or_else(|| home.join(".claude"));
        let name = self.argv.first().map_or("", String::as_str);
        agent_kit::agent_lock::program(name, self.variable("PATH"), &self.folder, &config)
    }
}

/// Finds the program of a start, or returns why it must not run at all.
#[cfg(target_os = "linux")]
async fn checked(spec: &SpawnSpec) -> Result<Checked, String> {
    let folder = spec.cwd.clone();
    let asked = Wanted {
        argv: spec.argv.clone(),
        folder: folder
            .ok_or_else(|| "the thread has no folder".to_owned())?
            .into(),
        helper: PathBuf::new(),
        copies: PathBuf::new(),
        environ: crate::agent_proc::locked_environ(&spec.env, &spec.unset),
    };
    let found = gtk4::gio::spawn_blocking(move || asked.program())
        .await
        .unwrap_or_else(|_| Err("its program could not be looked for".to_owned()))?;
    Ok(Checked {
        path: found.path,
        search: found.search,
    })
}

/// Returns the program of a start as it is, where there is no lock.
#[cfg(not(target_os = "linux"))]
async fn checked(spec: &SpawnSpec) -> Result<Checked, String> {
    Ok(Checked {
        path: spec.argv.first().cloned().unwrap_or_default(),
        search: std::env::var("PATH").unwrap_or_default(),
    })
}

/// Puts a start in the lock, or returns why it cannot be.
#[cfg(target_os = "linux")]
async fn lock(spec: &mut SpawnSpec, found: &Checked) -> Result<(), String> {
    use crate::agent_proc::{key_root, locked_environ, Lock};
    let mut as_is = AgentEnv {
        env: spec.env.clone(),
        unset: spec.unset.clone(),
    };
    if let Some(why) = agent_core::agent_lock::variables_rule_out(|name| as_is.lookup(name)) {
        return Err(why.to_owned());
    }
    let folder = spec.cwd.clone().unwrap_or_default();
    for (name, value) in agent_core::agent_lock::SET_VARIABLES {
        spec.env.push((name.to_owned(), value.to_owned()));
    }
    spec.env
        .retain(|(name, _)| !agent_core::agent_lock::SIGN_IN_VARIABLES.contains(&name.as_str()));
    if let Some((name, value)) = agent_core::agent_lock::sign_in_variable(|n| as_is.lookup(n)) {
        spec.env.push((name.to_owned(), value));
    }
    let wanted = Wanted {
        argv: agent_core::agent_lock::claude_arguments(spec.argv.clone())?,
        folder: folder.into(),
        helper: helper()?,
        copies: key_root().map_err(|_| {
            "there is no runtime folder ($XDG_RUNTIME_DIR) for private copies".to_owned()
        })?,
        environ: locked_environ(&spec.env, &spec.unset),
    };
    let build = |wanted: Wanted| async move {
        gtk4::gio::spawn_blocking(move || wanted.build())
            .await
            .unwrap_or_else(|_| Err(Refusal::Other("building it failed".to_owned())))
    };
    let mut built = build(wanted.clone()).await;
    if matches!(built, Err(Refusal::SignInEnds)) {
        info!("renewing Claude's sign-in before its lock");
        as_is.env.push(("PATH".to_owned(), found.search.clone()));
        if let Err(why) = crate::claude_probe::probe_claude(&found.path, &as_is).await {
            warn!(why, "Claude could not be asked to renew its sign-in");
        }
        built = build(wanted).await;
    }
    let (argv, holds) = built.map_err(|refusal| match refusal {
        Refusal::SignInEnds => {
            "Claude's sign-in has run out and did not renew; sign in again".to_owned()
        }
        Refusal::Other(why) => why,
    })?;
    spec.argv = argv;
    spec.lock = Lock::Held(holds);
    Ok(())
}

/// Puts a start in the lock, which only Linux has.
#[cfg(not(target_os = "linux"))]
async fn lock(_spec: &mut SpawnSpec, _found: &Checked) -> Result<(), String> {
    let _ = (helper, AgentEnv::default);
    Err("the lock works only on Linux".to_owned())
}

impl Inner {
    /// Returns whether the lock covers this thread's next process.
    fn lock_covers(&self) -> bool {
        cfg!(target_os = "linux")
            && agent_lock_enabled()
            && self.child.is_none()
            && self.remote.is_none()
            && self.adapter.borrow().driver() == Driver::Claude
    }

    /// Returns whether the thread's agent runs in the lock, or will when it starts.
    pub(super) fn beside_lock(&self) -> bool {
        let held = self.lock.told.borrow().as_deref() == Some(LOCKED_NOTICE);
        held && self.state.borrow().alive || self.lock_covers() && !self.lock.asks()
    }

    /// Decides how the next process is held, and makes a thread without its lock ask.
    pub(super) fn plan_hold(&self) -> Hold {
        let refused = self.lock.refused.take();
        let hold = match (self.lock_covers(), refused) {
            (false, _) => Hold::Free,
            (true, false) => Hold::Locked,
            (true, true) => Hold::Asking,
        };
        if hold == Hold::Free {
            self.lock.told.take();
        }
        let asks = hold == Hold::Asking;
        self.lock.asks.set(asks);
        self.adapter.borrow_mut().ask_every_command(asks);
        let mode = self.open.borrow().mode;
        if asks && !matches!(mode, Mode::Ask | Mode::Plan) {
            self.wanted_mode.set(Mode::Ask);
            self.open.borrow_mut().mode = Mode::Ask;
            self.state.borrow_mut().mode = Mode::Ask;
            self.emit(Envelope::new(Event::ModeChanged { mode: Mode::Ask }));
        }
        hold
    }

    /// Says how the agent is held, once for each change.
    fn tell_hold(&self, text: String) {
        if self.lock.told.borrow().as_ref() != Some(&text) {
            self.notice(text.clone());
            self.lock.told.replace(Some(text));
        }
    }

    /// Returns whether the running process has yet to agree to ask before every command.
    pub(super) fn awaits_asking(&self) -> bool {
        self.lock.asks() && !self.adapter.borrow().handshake_answered()
    }

    /// Stops this start's agent if it has not agreed to ask in time.
    pub(super) fn limit_asking(self: &Rc<Self>, generation: u64) {
        let span = self.lock.patience.get().unwrap_or(AGREES_WITHIN);
        let weak = Rc::downgrade(self);
        let late = self.surroundings.clock.wait(span);
        glib::spawn_future_local(async move {
            late.await;
            let Some(inner) = weak.upgrade() else { return };
            let runs = inner.proc.borrow().as_ref().is_some_and(|p| p.is_alive());
            if inner.generation.get() != generation || !runs || !inner.awaits_asking() {
                return;
            }
            warn!("the agent did not answer whether it asks before every command");
            inner.give_up_on(
                generation,
                &format!(
                    "The system lock could not start, and the agent did not agree within {} \
                     seconds to ask before every command.",
                    span.as_secs()
                ),
            );
        });
    }

    /// Sends what waited for the agent to agree to ask, or stops an agent that did not agree.
    pub(super) fn settle_asking(self: &Rc<Self>, generation: u64) -> bool {
        if !self.lock.asks() {
            return true;
        }
        let refused = self.adapter.borrow().handshake_refused();
        if let Some(why) = refused {
            warn!(%why, "the agent did not agree to ask before every command");
            self.give_up_on(
                generation,
                &format!(
                    "The system lock could not start, and the agent did not agree to ask before \
                     every command: {why}."
                ),
            );
            return false;
        }
        if !self.awaits_asking() {
            let held = self.starting.borrow_mut().take();
            if let Some(held) = held {
                self.flush_start_writes(held.generation, held.writes, held.prompts);
            }
        }
        true
    }

    /// Spawns a process in the lock, or one that asks before every command if it cannot start.
    pub(super) fn spawn_in_lock(
        self: &Rc<Self>,
        generation: u64,
        mut spec: SpawnSpec,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
    ) {
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes,
            prompts,
        });
        self.state.borrow_mut().alive = true;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let locked = match checked(&spec).await {
                Ok(found) => Ok((lock(&mut spec, &found).await, found)),
                Err(why) => Err(why),
            };
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() != generation || inner.stopping.get() {
                return;
            }
            let Some(pending) = inner
                .starting
                .borrow_mut()
                .take_if(|p| p.generation == generation)
            else {
                return;
            };
            let refused = match locked {
                Ok((Ok(()), _)) => None,
                Ok((Err(why), found)) => Some((why, found)),
                Err(why) => {
                    warn!(%why, "the agent was not started");
                    let message = format!("The agent was not started: {why}.");
                    if inner.rollback.borrow().is_some() {
                        inner.not_spawned(message);
                        inner.flush_or_keep(generation, pending.writes, pending.prompts);
                        return;
                    }
                    inner.error(message);
                    inner.finish_process(Some(1), false, None);
                    inner.keep_unsent_prompts(pending.prompts);
                    return;
                }
            };
            if let Some((why, found)) = refused {
                warn!(%why, "the agent's lock could not start");
                inner.lock.refused.set(true);
                let mut spec = inner.launch_spec();
                if inner.lock.asks() {
                    found.bind(&mut spec);
                    inner.tell_hold(format!(
                        "The system lock could not start: {why}. {ASKS_NOTICE}"
                    ));
                }
                inner.spawn_spec_with_writes(generation, spec, pending.writes, pending.prompts);
                return;
            }
            inner.tell_hold(LOCKED_NOTICE.to_owned());
            inner.spawn_spec_now(generation, spec, None);
            inner.flush_or_keep(generation, pending.writes, pending.prompts);
        });
    }
}

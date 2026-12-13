//! Authority: task modes, the live mode ceiling, depth, workspace rules,
//! Inherited authority and the revocation table.

use serde::{Deserialize, Serialize};

use super::error::ErrorCode;
use super::ids::{AuthorityEpoch, WorkerId};
use super::mailbox::{kind_allowed, Direction, MessageKind};
use super::wire::WorkspaceRequest;
use crate::adapter::Mode;

/// A supervised child's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskMode {
    Ask,
    AcceptEdits,
    Plan,
}

impl TaskMode {
    pub const ALL: [TaskMode; 3] = [TaskMode::Ask, TaskMode::AcceptEdits, TaskMode::Plan];

    /// The session mode the child runs in.
    pub fn as_mode(self) -> Mode {
        match self {
            TaskMode::Ask => Mode::Ask,
            TaskMode::AcceptEdits => Mode::AcceptEdits,
            TaskMode::Plan => Mode::Plan,
        }
    }

    /// Whether the mode can change files or run commands (and so needs an isolated worktree).
    pub fn writes(self) -> bool {
        match self {
            TaskMode::Ask | TaskMode::AcceptEdits => true,
            TaskMode::Plan => false,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TaskMode::Ask => "ask",
            TaskMode::AcceptEdits => "accept_edits",
            TaskMode::Plan => "plan",
        }
    }
}

/// What a parent lets a child do beyond reading, when it says so at spawn. A declaration only
/// narrows the task mode: a call outside it is the parent's intent and is denied, never asked
/// (so no rule or dangerous permissive mode can approve it). With none declared the task mode
/// alone decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Change files in its worktree.
    Edit,
    /// Run shell commands.
    Exec,
    /// Fetch or search the web.
    Network,
}

impl Capability {
    pub const ALL: [Capability; 3] = [Capability::Edit, Capability::Exec, Capability::Network];

    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Edit => "edit",
            Capability::Exec => "exec",
            Capability::Network => "network",
        }
    }

    /// Whether a child in `mode` can hold it at all: a plan child neither edits nor runs
    /// commands, whatever is declared.
    pub fn fits(self, mode: TaskMode) -> bool {
        match self {
            Capability::Edit | Capability::Exec => mode.writes(),
            Capability::Network => true,
        }
    }
}

/// `caps` sorted with no duplicates: the one stored and compared form.
pub fn normalize_capabilities(mut caps: Vec<Capability>) -> Vec<Capability> {
    caps.sort();
    caps.dedup();
    caps
}

/// A declaration may not name what its task mode cannot do: refused rather than silently cut,
/// so the parent learns its request meant nothing.
pub fn capabilities_allowed(mode: TaskMode, caps: &[Capability]) -> Result<(), Capability> {
    match caps.iter().find(|c| !c.fits(mode)) {
        Some(c) => Err(*c),
        None => Ok(()),
    }
}

/// The capabilities a new child holds. Under a parent that declared none, its own declaration
/// (or none). Under a restricted parent it never holds more: none declared inherits the
/// parent's (cut to what its mode can hold), and a declaration naming more is refused.
pub fn inherit_capabilities(
    parent: Option<&[Capability]>,
    requested: Option<Vec<Capability>>,
    mode: TaskMode,
) -> Result<Option<Vec<Capability>>, ErrorCode> {
    match (parent, requested) {
        (None, requested) => Ok(requested),
        (Some(parent), None) => Ok(Some(
            parent.iter().copied().filter(|c| c.fits(mode)).collect(),
        )),
        (Some(parent), Some(requested)) if requested.iter().all(|c| parent.contains(c)) => {
            Ok(Some(requested))
        }
        (Some(_), Some(_)) => Err(ErrorCode::AuthorityDenied),
    }
}

const CEILING_ACCEPT_EDITS: [TaskMode; 3] = [TaskMode::AcceptEdits, TaskMode::Ask, TaskMode::Plan];
const CEILING_ASK: [TaskMode; 2] = [TaskMode::Ask, TaskMode::Plan];
const CEILING_PLAN: [TaskMode; 1] = [TaskMode::Plan];

/// Mode ceiling, applied to the principal's mode after [`Mode::delegation_safe`]: an
/// unattended Bypass session may start Accept edits children, but Bypass itself never
/// propagates (a child's mode is fixed at its task mode).
pub fn ceiling(principal_mode: Mode) -> &'static [TaskMode] {
    match principal_mode.delegation_safe() {
        Mode::AcceptEdits | Mode::Bypass => &CEILING_ACCEPT_EDITS,
        Mode::Ask => &CEILING_ASK,
        Mode::Plan => &CEILING_PLAN,
    }
}

/// Whether `requested` is within the ceiling of `principal_mode`.
pub fn permits(principal_mode: Mode, requested: TaskMode) -> bool {
    ceiling(principal_mode).contains(&requested)
}

/// The root is depth 0. A tree goes as deep as its agents take it: a worker at any depth may
/// spawn, as far as its depth can be counted.
pub fn can_spawn(depth: u8) -> bool {
    depth < u8::MAX
}

/// Writers (`ask`, `accept_edits`) need an isolated worktree; a shared read-only tree needs
/// `plan`. Whether the provider's read-only enforcement is proven is
/// the route's question, not this one.
pub fn workspace_allowed(mode: TaskMode, ws: &WorkspaceRequest) -> Result<(), ErrorCode> {
    match ws {
        WorkspaceRequest::SharedReadOnly if mode.writes() => Err(ErrorCode::UnsupportedWorkspace),
        WorkspaceRequest::SharedReadOnly | WorkspaceRequest::IsolatedWorktree { .. } => Ok(()),
    }
}

/// Whether a child takes the user's own MCP servers: they are network access, which a child has
/// when its parent declared `network`, or declared nothing and the child writes. A plan child
/// has none unless declared.
pub fn inherits_mcp(mode: TaskMode, declared: Option<&[Capability]>) -> bool {
    declared.map_or(mode.writes(), |declared| {
        declared.contains(&Capability::Network)
    })
}

/// The capabilities a principal effectively holds: its declared list when it has one (cut to
/// what `mode` allows), or every capability `mode` allows when none were declared. A plan
/// principal with nothing declared holds none: it has network only when declared.
pub fn effective_capabilities(mode: Mode, declared: Option<&[Capability]>) -> Vec<Capability> {
    let plan = matches!(mode.delegation_safe(), Mode::Plan);
    let fits = |c: Capability| match c {
        Capability::Edit | Capability::Exec => !plan,
        Capability::Network => true,
    };
    let caps: Vec<Capability> = match declared {
        Some(list) => list.iter().copied().filter(|c| fits(*c)).collect(),
        None if plan => Vec::new(),
        None => Capability::ALL.into_iter().filter(|c| fits(*c)).collect(),
    };
    normalize_capabilities(caps)
}

/// A peer `instruction` requires the sender's effective capabilities to cover the recipient's so
/// declared capability restrictions cannot be laundered through a more-capable sibling.
/// `question`, `report` and `reply` (and non-peer directions) are judged by mode ceiling only.
pub fn peer_capabilities_allowed(
    dir: Direction,
    kind: MessageKind,
    sender_mode: Mode,
    sender_caps: Option<&[Capability]>,
    recipient_mode: Option<TaskMode>,
    recipient_caps: Option<&[Capability]>,
) -> Result<(), ErrorCode> {
    if dir != Direction::Peer || kind != MessageKind::Instruction {
        return Ok(());
    }
    let Some(r_mode) = recipient_mode else {
        return Err(ErrorCode::AuthorityDenied);
    };
    let sender = effective_capabilities(sender_mode, sender_caps);
    let recipient = effective_capabilities(r_mode.as_mode(), recipient_caps);
    if recipient.iter().all(|c| sender.contains(c)) {
        Ok(())
    } else {
        Err(ErrorCode::AuthorityDenied)
    }
}

/// Every parent→child or peer delivery, any kind: the recipient's `task_mode` must be within the
/// sender's live ceiling (an unknown recipient mode is refused). Child→parent: kind rules only.
/// Called at acceptance and again at dispatch.
pub fn delivery_allowed(
    dir: Direction,
    kind: MessageKind,
    sender_mode: Mode,
    recipient_mode: Option<TaskMode>,
) -> Result<(), ErrorCode> {
    if !kind_allowed(dir, kind) {
        return Err(ErrorCode::InvalidArgument);
    }
    match dir {
        Direction::ChildToParent => Ok(()),
        Direction::ParentToChild | Direction::Peer => match recipient_mode {
            Some(m) if permits(sender_mode, m) => Ok(()),
            _ => Err(ErrorCode::AuthorityDenied),
        },
    }
}

/// What a worker's own path into the filesystem is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceScope {
    Shared {
        root: String,
    },
    Lease {
        source_repo: String,
        worktree: String,
        base_commit: String,
        allowed_relative: Vec<String>,
    },
}

/// The authority a worker holds, inherited down the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedAuthority {
    pub worker: WorkerId,
    pub root: WorkerId,
    pub parent: Option<WorkerId>,
    pub epoch: AuthorityEpoch,
    pub policy_revision: u64,
    /// The worker's effective mode, which is the ceiling for what it starts.
    pub mode_ceiling: Mode,
    pub depth: u8,
    pub workspace: WorkspaceScope,
}

/// How permissive a mode is as a delegation ceiling: Plan < Ask < AcceptEdits (Bypass lends
/// AcceptEdits, see [`Mode::delegation_safe`]).
fn rank(mode: Mode) -> u8 {
    match mode.delegation_safe() {
        Mode::Plan => 0,
        Mode::Ask => 1,
        Mode::AcceptEdits | Mode::Bypass => 2,
    }
}

impl InheritedAuthority {
    /// The child's root = `self.root`, parent = `Some(self.worker)`, depth = `self.depth + 1`
    /// (`AuthorityDenied` only past what a depth can count), mode within `ceiling(self.mode_ceiling)`
    /// (`AuthorityDenied` otherwise), epoch = `self.epoch`.
    pub fn child(
        &self,
        child: WorkerId,
        mode: TaskMode,
        scope: WorkspaceScope,
    ) -> Result<InheritedAuthority, ErrorCode> {
        if !can_spawn(self.depth) {
            return Err(ErrorCode::AuthorityDenied);
        }
        if !permits(self.mode_ceiling, mode) {
            return Err(ErrorCode::AuthorityDenied);
        }
        Ok(InheritedAuthority {
            worker: child,
            root: self.root.clone(),
            parent: Some(self.worker.clone()),
            epoch: self.epoch,
            policy_revision: self.policy_revision,
            mode_ceiling: mode.as_mode(),
            depth: self.depth + 1,
            workspace: scope,
        })
    }

    /// The same authority with its ceiling narrowed to `mode` if that is narrower. Never
    /// widens, and never yields Bypass.
    pub fn narrow(&self, mode: Mode) -> InheritedAuthority {
        let current = self.mode_ceiling.delegation_safe();
        let proposed = mode.delegation_safe();
        let mut out = self.clone();
        out.mode_ceiling = if rank(proposed) < rank(current) {
            proposed
        } else {
            current
        };
        out
    }
}

/// An event that may revoke credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationEvent {
    /// The user stopped the root.
    RootStop,
    /// The user narrowed the root's mode.
    RootRestriction {
        new_mode: Mode,
    },
    /// The user widened the root's mode: no bump.
    RootWidening,
    Close(WorkerId),
    /// The observed exit of a worker's process generation.
    GenerationExited(WorkerId),
    AppShutdown,
}

impl RevocationEvent {
    /// Whether the event covers the whole tree: exactly the events whose [`revocation`] scope
    /// is [`RevocationScope::Root`].
    pub fn is_root_wide(&self) -> bool {
        match self {
            RevocationEvent::RootStop
            | RevocationEvent::RootRestriction { .. }
            | RevocationEvent::AppShutdown => true,
            RevocationEvent::RootWidening
            | RevocationEvent::Close(_)
            | RevocationEvent::GenerationExited(_) => false,
        }
    }
}

/// Which part of the tree a bump covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationScope {
    Root,
    Subtree(WorkerId),
    None,
}

/// What a revocation does. The caller applies it (connections get `revoked`, then close).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationEffect {
    /// Bump the root's authority epoch once.
    pub bump: bool,
    pub scope: RevocationScope,
    /// Workers whose current token dies.
    pub kill_tokens: Vec<WorkerId>,
    /// Workers whose runs are interrupted and processes stopped.
    pub stop_processes: Vec<WorkerId>,
    /// Workers marked `restricted` (no automatic rebind; sends refused; still readable).
    pub mark_restricted: Vec<WorkerId>,
    /// The root's own token stays valid.
    pub keep_root_token: bool,
}

/// The root of a tree snapshot: the first entry with no parent.
fn tree_root(tree: &[(WorkerId, Option<WorkerId>, Option<TaskMode>)]) -> Option<&WorkerId> {
    tree.iter().find(|(_, p, _)| p.is_none()).map(|(w, _, _)| w)
}

/// `of` and every descendant, in tree order (breadth first). Bounded by the snapshot's size.
fn subtree(
    tree: &[(WorkerId, Option<WorkerId>, Option<TaskMode>)],
    of: &WorkerId,
) -> Vec<WorkerId> {
    let mut out = vec![of.clone()];
    let mut i = 0;
    while i < out.len() && out.len() <= tree.len() {
        let current = out[i].clone();
        for (w, p, _) in tree {
            if p.as_ref() == Some(&current) && !out.contains(w) {
                out.push(w.clone());
            }
        }
        i += 1;
    }
    out
}

/// Credential revocation over a caller-supplied tree snapshot:
/// `(worker, parent, task_mode)`, the root having no parent.
pub fn revocation(
    event: &RevocationEvent,
    tree: &[(WorkerId, Option<WorkerId>, Option<TaskMode>)],
) -> RevocationEffect {
    let root = tree_root(tree);
    let descendants: Vec<WorkerId> = match root {
        Some(r) => subtree(tree, r).into_iter().skip(1).collect(),
        None => Vec::new(),
    };
    let nothing = RevocationEffect {
        bump: false,
        scope: RevocationScope::None,
        kill_tokens: Vec::new(),
        stop_processes: Vec::new(),
        mark_restricted: Vec::new(),
        keep_root_token: true,
    };
    match event {
        RevocationEvent::RootStop => RevocationEffect {
            bump: true,
            scope: RevocationScope::Root,
            kill_tokens: descendants.clone(),
            stop_processes: descendants,
            mark_restricted: Vec::new(),
            keep_root_token: true,
        },
        RevocationEvent::RootRestriction { new_mode } => {
            let out: Vec<WorkerId> = descendants
                .into_iter()
                .filter(|w| {
                    let mode = tree
                        .iter()
                        .find(|(x, _, _)| x == w)
                        .and_then(|(_, _, m)| *m);
                    !matches!(mode, Some(m) if permits(*new_mode, m))
                })
                .collect();
            RevocationEffect {
                bump: true,
                scope: RevocationScope::Root,
                kill_tokens: out.clone(),
                stop_processes: out.clone(),
                mark_restricted: out,
                keep_root_token: true,
            }
        }
        RevocationEvent::RootWidening => nothing,
        RevocationEvent::Close(w) => {
            let all = subtree(tree, w);
            RevocationEffect {
                bump: true,
                scope: RevocationScope::Subtree(w.clone()),
                kill_tokens: all.clone(),
                stop_processes: all,
                mark_restricted: Vec::new(),
                keep_root_token: root != Some(w),
            }
        }
        RevocationEvent::GenerationExited(w) => RevocationEffect {
            bump: true,
            scope: RevocationScope::Subtree(w.clone()),
            kill_tokens: vec![w.clone()],
            stop_processes: Vec::new(),
            mark_restricted: Vec::new(),
            keep_root_token: root != Some(w),
        },
        RevocationEvent::AppShutdown => {
            let all: Vec<WorkerId> = tree.iter().map(|(w, _, _)| w.clone()).collect();
            RevocationEffect {
                bump: true,
                scope: RevocationScope::Root,
                kill_tokens: all.clone(),
                stop_processes: all,
                mark_restricted: Vec::new(),
                keep_root_token: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_never_widen_a_mode_or_a_parent() {
        use Capability::{Edit, Exec, Network};
        assert_eq!(
            normalize_capabilities(vec![Network, Edit, Network]),
            [Edit, Network]
        );
        for c in Capability::ALL {
            assert!(c.fits(TaskMode::Ask) && c.fits(TaskMode::AcceptEdits));
            assert_eq!(serde_json::to_value(c).ok(), Some(c.as_str().into()));
        }
        // A plan child can only be granted the network.
        assert_eq!(capabilities_allowed(TaskMode::Plan, &[Network]), Ok(()));
        assert_eq!(
            capabilities_allowed(TaskMode::Plan, &[Network, Exec]),
            Err(Exec)
        );
        assert_eq!(capabilities_allowed(TaskMode::Ask, &[Edit, Exec]), Ok(()));

        // A parent with no declaration passes on whatever the child asks for, or nothing.
        assert_eq!(inherit_capabilities(None, None, TaskMode::Ask), Ok(None));
        assert_eq!(
            inherit_capabilities(None, Some(vec![Exec]), TaskMode::Ask),
            Ok(Some(vec![Exec]))
        );
        // A restricted parent's limits reach its child, cut to the child's mode.
        assert_eq!(
            inherit_capabilities(Some(&[Edit, Network]), None, TaskMode::Plan),
            Ok(Some(vec![Network]))
        );
        assert_eq!(
            inherit_capabilities(Some(&[Edit]), Some(vec![]), TaskMode::Ask),
            Ok(Some(vec![]))
        );
        assert_eq!(
            inherit_capabilities(Some(&[Edit]), Some(vec![Edit, Exec]), TaskMode::Ask),
            Err(ErrorCode::AuthorityDenied)
        );
    }

    const MODES: [Mode; 4] = [Mode::Ask, Mode::AcceptEdits, Mode::Plan, Mode::Bypass];

    fn w(s: &str) -> WorkerId {
        WorkerId::parse(&format!("w_{s}")).expect("valid id")
    }

    #[test]
    fn root_wide_events_are_those_scoped_to_the_root() {
        let tree = vec![
            (w("root0000"), None, None),
            (w("child000"), Some(w("root0000")), None),
        ];
        let mut events = vec![
            RevocationEvent::RootStop,
            RevocationEvent::RootWidening,
            RevocationEvent::Close(w("child000")),
            RevocationEvent::Close(w("root0000")),
            RevocationEvent::GenerationExited(w("child000")),
            RevocationEvent::AppShutdown,
        ];
        events.extend(MODES.map(|new_mode| RevocationEvent::RootRestriction { new_mode }));
        for event in events {
            assert_eq!(
                event.is_root_wide(),
                revocation(&event, &tree).scope == RevocationScope::Root,
                "{event:?}"
            );
        }
    }

    fn root_authority(mode: Mode) -> InheritedAuthority {
        InheritedAuthority {
            worker: w("root0000"),
            root: w("root0000"),
            parent: None,
            epoch: AuthorityEpoch(3),
            policy_revision: 1,
            mode_ceiling: mode,
            depth: 0,
            workspace: WorkspaceScope::Shared {
                root: "/repo".into(),
            },
        }
    }

    fn lease() -> WorkspaceScope {
        WorkspaceScope::Lease {
            source_repo: "/repo".into(),
            worktree: "/wt".into(),
            base_commit: "abc".into(),
            allowed_relative: vec![],
        }
    }

    #[test]
    fn task_mode_all_is_exhaustive() {
        fn next(m: TaskMode) -> Option<TaskMode> {
            match m {
                TaskMode::Ask => Some(TaskMode::AcceptEdits),
                TaskMode::AcceptEdits => Some(TaskMode::Plan),
                TaskMode::Plan => None,
            }
        }
        let mut walked = vec![TaskMode::Ask];
        while let Some(m) = next(*walked.last().expect("non-empty")) {
            walked.push(m);
        }
        assert_eq!(walked, TaskMode::ALL);
        for m in TaskMode::ALL {
            assert_eq!(
                serde_json::to_value(m).expect("ser"),
                serde_json::json!(m.as_str())
            );
            assert_eq!(m.writes(), m != TaskMode::Plan);
        }
    }

    #[test]
    fn ceiling_table_covers_every_mode() {
        assert_eq!(
            ceiling(Mode::AcceptEdits),
            &[TaskMode::AcceptEdits, TaskMode::Ask, TaskMode::Plan]
        );
        assert_eq!(ceiling(Mode::Ask), &[TaskMode::Ask, TaskMode::Plan]);
        assert_eq!(ceiling(Mode::Bypass), ceiling(Mode::AcceptEdits));
        assert_eq!(ceiling(Mode::Plan), &[TaskMode::Plan]);
    }

    #[test]
    fn permits_covers_every_pair() {
        for m in MODES {
            for t in TaskMode::ALL {
                let expected = match (m, t) {
                    (Mode::AcceptEdits | Mode::Bypass, _) => true,
                    (Mode::Ask, TaskMode::AcceptEdits) => false,
                    (Mode::Ask, _) => true,
                    (Mode::Plan, TaskMode::Plan) => true,
                    (Mode::Plan, _) => false,
                };
                assert_eq!(permits(m, t), expected, "{m:?} {t:?}");
            }
        }
    }

    #[test]
    fn depth_and_workspace_rules() {
        assert!(can_spawn(0));
        assert!(can_spawn(1));
        assert!(can_spawn(2));
        assert!(can_spawn(u8::MAX - 1));
        let shared = WorkspaceRequest::SharedReadOnly;
        let wt = WorkspaceRequest::IsolatedWorktree { base: None };
        assert_eq!(
            workspace_allowed(TaskMode::Ask, &shared),
            Err(ErrorCode::UnsupportedWorkspace)
        );
        assert_eq!(
            workspace_allowed(TaskMode::AcceptEdits, &shared),
            Err(ErrorCode::UnsupportedWorkspace)
        );
        assert_eq!(workspace_allowed(TaskMode::Plan, &shared), Ok(()));
        for m in TaskMode::ALL {
            assert_eq!(workspace_allowed(m, &wt), Ok(()));
        }
    }

    #[test]
    fn delivery_allowed_applies_the_ceiling_to_every_parent_to_child_kind() {
        // A Plan sender to an accept_edits child: refused for instruction and reply alike.
        for kind in [MessageKind::Instruction, MessageKind::Reply] {
            assert_eq!(
                delivery_allowed(
                    Direction::ParentToChild,
                    kind,
                    Mode::Plan,
                    Some(TaskMode::AcceptEdits)
                ),
                Err(ErrorCode::AuthorityDenied)
            );
        }
        let kinds = [
            MessageKind::Instruction,
            MessageKind::Report,
            MessageKind::Question,
            MessageKind::Reply,
        ];
        for dir in [
            Direction::ParentToChild,
            Direction::ChildToParent,
            Direction::Peer,
        ] {
            for kind in kinds {
                let r = delivery_allowed(dir, kind, Mode::AcceptEdits, Some(TaskMode::Ask));
                let expected = if kind_allowed(dir, kind) {
                    Ok(())
                } else {
                    Err(ErrorCode::InvalidArgument)
                };
                assert_eq!(r, expected, "{dir:?} {kind:?}");
            }
        }
        // Peer sends obey the sender's mode ceiling for every kind: a Plan worker cannot
        // message a writing sibling, while a Plan→Plan peer send is allowed.
        for kind in kinds {
            assert_eq!(
                delivery_allowed(Direction::Peer, kind, Mode::Plan, Some(TaskMode::Ask)),
                Err(ErrorCode::AuthorityDenied),
                "Plan -> Ask peer {kind:?}"
            );
            assert_eq!(
                delivery_allowed(
                    Direction::Peer,
                    kind,
                    Mode::Plan,
                    Some(TaskMode::AcceptEdits)
                ),
                Err(ErrorCode::AuthorityDenied),
                "Plan -> AcceptEdits peer {kind:?}"
            );
            assert_eq!(
                delivery_allowed(Direction::Peer, kind, Mode::Plan, Some(TaskMode::Plan)),
                Ok(()),
                "Plan -> Plan peer {kind:?}"
            );
            assert_eq!(
                delivery_allowed(
                    Direction::Peer,
                    kind,
                    Mode::Ask,
                    Some(TaskMode::AcceptEdits)
                ),
                Err(ErrorCode::AuthorityDenied),
                "Ask -> AcceptEdits peer {kind:?}"
            );
            assert_eq!(
                delivery_allowed(Direction::Peer, kind, Mode::AcceptEdits, None),
                Err(ErrorCode::AuthorityDenied),
                "unknown recipient mode peer {kind:?}"
            );
        }
        // A child→parent report is judged by kind only.
        assert_eq!(
            delivery_allowed(
                Direction::ChildToParent,
                MessageKind::Report,
                Mode::Plan,
                None
            ),
            Ok(())
        );
        // An unknown recipient mode is refused.
        assert_eq!(
            delivery_allowed(
                Direction::ParentToChild,
                MessageKind::Instruction,
                Mode::AcceptEdits,
                None
            ),
            Err(ErrorCode::AuthorityDenied)
        );
    }

    #[test]
    fn peer_instructions_cannot_launder_declared_capabilities() {
        use Capability::{Edit, Exec, Network};
        // No-edit sender cannot instruct an edit-capable sibling.
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Ask,
                Some(&[Network]),
                Some(TaskMode::Ask),
                None,
            ),
            Err(ErrorCode::AuthorityDenied)
        );
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Ask,
                Some(&[Exec]),
                Some(TaskMode::Ask),
                Some(&[Edit]),
            ),
            Err(ErrorCode::AuthorityDenied)
        );
        // Non-instruction peer messages are judged by mode ceiling only.
        for kind in [
            MessageKind::Question,
            MessageKind::Report,
            MessageKind::Reply,
        ] {
            assert_eq!(
                peer_capabilities_allowed(
                    Direction::Peer,
                    kind,
                    Mode::Ask,
                    Some(&[Network]),
                    Some(TaskMode::Ask),
                    None,
                ),
                Ok(()),
                "{kind:?}"
            );
        }
        // Sender covering recipient's effective capabilities is allowed.
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Ask,
                Some(&[Edit, Network]),
                Some(TaskMode::Ask),
                Some(&[Edit]),
            ),
            Ok(())
        );
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Ask,
                None,
                Some(TaskMode::Ask),
                Some(&[Edit, Exec]),
            ),
            Ok(())
        );
        // A plan sender with nothing declared has no network, so it cannot drive a plan
        // sibling declared network; an undeclared plan sibling it may instruct.
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Plan,
                None,
                Some(TaskMode::Plan),
                Some(&[Network]),
            ),
            Err(ErrorCode::AuthorityDenied)
        );
        assert_eq!(
            peer_capabilities_allowed(
                Direction::Peer,
                MessageKind::Instruction,
                Mode::Plan,
                None,
                Some(TaskMode::Plan),
                None,
            ),
            Ok(())
        );
    }

    #[test]
    fn child_and_narrow_never_widen() {
        for parent_mode in MODES {
            let root = root_authority(parent_mode);
            for t in TaskMode::ALL {
                match root.child(w("child000"), t, lease()) {
                    Ok(c) => {
                        assert!(permits(parent_mode, t));
                        assert!(rank(c.mode_ceiling) <= rank(parent_mode));
                        assert_ne!(c.mode_ceiling, Mode::Bypass);
                    }
                    Err(e) => {
                        assert_eq!(e, ErrorCode::AuthorityDenied);
                        assert!(!permits(parent_mode, t));
                    }
                }
            }
            for m in MODES {
                let n = root.narrow(m);
                assert!(rank(n.mode_ceiling) <= rank(parent_mode));
                assert!(rank(n.mode_ceiling) <= rank(m));
                assert_ne!(n.mode_ceiling, Mode::Bypass);
            }
        }
    }

    #[test]
    fn lineage_follows_the_tree_at_any_depth() {
        let root = root_authority(Mode::AcceptEdits);
        let a = root
            .child(w("aaaaaaaa"), TaskMode::Ask, lease())
            .expect("a");
        assert_eq!(a.parent, Some(root.worker.clone()));
        assert_eq!(a.root, root.worker);
        assert_eq!(a.depth, 1);
        assert_eq!(a.epoch, root.epoch);
        let b = a.child(w("bbbbbbbb"), TaskMode::Plan, lease()).expect("b");
        assert_eq!(b.parent, Some(a.worker));
        assert_eq!(b.root, root.worker);
        assert_eq!(b.depth, 2);
        let c = b.child(w("cccccccc"), TaskMode::Plan, lease()).expect("c");
        assert_eq!(c.parent, Some(b.worker));
        assert_eq!(c.depth, 3);
    }

    fn tree() -> Vec<(WorkerId, Option<WorkerId>, Option<TaskMode>)> {
        vec![
            (w("root0000"), None, None),
            (
                w("aaaaaaaa"),
                Some(w("root0000")),
                Some(TaskMode::AcceptEdits),
            ),
            (w("bbbbbbbb"), Some(w("root0000")), Some(TaskMode::Plan)),
            (w("a1a1a1a1"), Some(w("aaaaaaaa")), Some(TaskMode::Plan)),
            (w("a2a2a2a2"), Some(w("aaaaaaaa")), Some(TaskMode::Ask)),
        ]
    }

    #[test]
    fn revocation_follows_the_contract_table() {
        let t = tree();
        let stop = revocation(&RevocationEvent::RootStop, &t);
        assert!(stop.bump);
        assert_eq!(stop.scope, RevocationScope::Root);
        assert!(stop.keep_root_token);
        assert_eq!(stop.kill_tokens.len(), 4);
        assert!(!stop.kill_tokens.contains(&w("root0000")));
        assert_eq!(stop.stop_processes, stop.kill_tokens);

        let restrict = revocation(
            &RevocationEvent::RootRestriction {
                new_mode: Mode::Ask,
            },
            &t,
        );
        assert!(restrict.bump);
        assert!(restrict.keep_root_token);
        assert_eq!(restrict.kill_tokens, vec![w("aaaaaaaa")]);
        assert_eq!(restrict.mark_restricted, vec![w("aaaaaaaa")]);
        assert_eq!(restrict.stop_processes, vec![w("aaaaaaaa")]);
        let to_plan = revocation(
            &RevocationEvent::RootRestriction {
                new_mode: Mode::Plan,
            },
            &t,
        );
        assert_eq!(to_plan.mark_restricted, vec![w("aaaaaaaa"), w("a2a2a2a2")]);

        let widen = revocation(&RevocationEvent::RootWidening, &t);
        assert!(!widen.bump);
        assert_eq!(widen.scope, RevocationScope::None);
        assert!(widen.kill_tokens.is_empty());

        let close = revocation(&RevocationEvent::Close(w("aaaaaaaa")), &t);
        assert!(close.bump);
        assert_eq!(close.scope, RevocationScope::Subtree(w("aaaaaaaa")));
        assert_eq!(
            close.kill_tokens,
            vec![w("aaaaaaaa"), w("a1a1a1a1"), w("a2a2a2a2")]
        );
        assert_eq!(close.stop_processes, close.kill_tokens);
        assert!(close.keep_root_token);

        let exited = revocation(&RevocationEvent::GenerationExited(w("aaaaaaaa")), &t);
        assert!(exited.bump);
        assert_eq!(exited.kill_tokens, vec![w("aaaaaaaa")]);
        assert!(exited.stop_processes.is_empty());
        let root_exit = revocation(&RevocationEvent::GenerationExited(w("root0000")), &t);
        assert!(!root_exit.keep_root_token);

        let shutdown = revocation(&RevocationEvent::AppShutdown, &t);
        assert!(shutdown.bump);
        assert_eq!(shutdown.kill_tokens.len(), 5);
        assert!(!shutdown.keep_root_token);
    }
}

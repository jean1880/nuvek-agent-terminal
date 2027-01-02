use std::collections::{HashMap, HashSet};

use agent_core::delegation::ids::{MessageId, WorkerId};
use agent_core::delegation::mailbox::MessageKind;
use agent_core::delegation::page::{InboxPart, InboxWalk, PageUnit};
use agent_core::delegation::wake::{InboxGroup, WakePolicy};
use agent_core::delegation::wire::{InboxOrder, Unread, UnreadMessage, MAX_UNREAD_LISTED};
use agent_core::event::WorkerState;
use rusqlite::params;

use super::delegation_typed::{message_id, name_of, parse_name, worker_id, PageQuery};
use super::{Result, Store};

const UNREAD_SQL: &str =
    "SELECT m.id, m.sender_worker_id, m.kind, m.operation_id IS NULL, m.event_seq, w.name, w.wake,
            w.state
     FROM delegation_messages m INDEXED BY delegation_messages_unread
     JOIN delegation_workers w ON w.id = m.sender_worker_id
     WHERE m.recipient_worker_id = ?1 AND m.presented_at IS NULL AND w.parent_id = ?1
     ORDER BY m.event_seq DESC";

/// A worker's unread messages from its children.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inbox {
    pub groups: Vec<InboxGroup>,
    pub unread: Unread,
}

/// One row of `UNREAD_SQL`.
struct UnreadRow {
    id: String,
    from: String,
    kind: String,
    app_written: bool,
    seq: i64,
    name: String,
    wake: String,
    state: String,
}

/// The messages of an inbox page, the last seq it covers and how an ordered one goes on.
pub(super) struct InboxUnits {
    pub units: Vec<PageUnit>,
    pub high_water: u64,
    walk: Option<InboxWalk>,
    unread: usize,
}

impl InboxUnits {
    /// Returns how an ordered read goes on once it has shown `shown` of these messages.
    pub fn walk_after(&self, shown: usize) -> Option<InboxWalk> {
        self.walk.map(|walk| InboxWalk {
            part: match walk.part {
                InboxPart::Unread if shown > self.unread => InboxPart::Read,
                part => part,
            },
            ..walk
        })
    }
}

fn seq_of(seq: i64) -> u64 {
    u64::try_from(seq).unwrap_or(0)
}

impl Store {
    /// Reads a worker's unread messages from its children, `shown` left out.
    pub fn delegation_inbox(&self, caller: &WorkerId, shown: &[MessageId]) -> Result<Inbox> {
        let shown: HashSet<&str> = shown.iter().map(MessageId::as_str).collect();
        let mut stmt = self.conn.prepare_cached(UNREAD_SQL)?;
        let rows = stmt.query_map(params![caller.as_str()], |r| {
            Ok(UnreadRow {
                id: r.get(0)?,
                from: r.get(1)?,
                kind: r.get(2)?,
                app_written: r.get(3)?,
                seq: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                name: r.get(5)?,
                wake: r.get(6)?,
                state: r.get(7)?,
            })
        })?;
        let closed = name_of(&WorkerState::Closed);
        let mut at: HashMap<(String, MessageKind, bool), usize> = HashMap::new();
        let mut inbox = Inbox::default();
        let (mut questions, mut others) = (Vec::new(), Vec::new());
        for row in rows {
            let row = row?;
            if shown.contains(row.id.as_str()) {
                continue;
            }
            let kind: MessageKind = parse_name("message kind", &row.kind)?;
            let from = worker_id(&row.from)?;
            inbox.unread.total += 1;
            let listed = if kind == MessageKind::Question {
                inbox.unread.questions += 1;
                &mut questions
            } else {
                &mut others
            };
            if listed.len() < MAX_UNREAD_LISTED {
                listed.push(UnreadMessage {
                    message_id: message_id(&row.id)?,
                    from: from.clone(),
                    kind,
                });
            }
            let i = *at
                .entry((row.from, kind, row.app_written))
                .or_insert_with(|| {
                    inbox.groups.push(InboxGroup {
                        from,
                        name: row.name,
                        policy: WakePolicy::from_stored(&row.wake),
                        closed: row.state == closed,
                        kind,
                        app_written: row.app_written,
                        count: 0,
                        newest: seq_of(row.seq),
                    });
                    inbox.groups.len() - 1
                });
            inbox.groups[i].count += 1;
        }
        questions.extend(others);
        questions.truncate(MAX_UNREAD_LISTED);
        inbox.unread.messages = questions;
        Ok(inbox)
    }

    /// Stores which of a worker's messages wake its parent.
    pub fn set_delegation_worker_wake(&self, worker: &str, wake: WakePolicy) -> Result<()> {
        self.conn.execute(
            "UPDATE delegation_workers SET wake = ?2 WHERE id = ?1",
            params![worker, name_of(&wake)],
        )?;
        Ok(())
    }

    /// Records git's own folder for a worker's worktree in its launch record.
    pub fn set_delegation_worktree_admin(
        &self,
        worker: &str,
        admin: &std::path::Path,
    ) -> Result<()> {
        let Some(admin) = admin.to_str() else {
            return Ok(());
        };
        self.conn.execute(
            "UPDATE delegation_workers
             SET launch_json = json_set(launch_json, '$.worktree_admin', ?2)
             WHERE id = ?1 AND json_valid(launch_json)",
            params![worker, admin],
        )?;
        Ok(())
    }

    /// Records the newest message a worker was woken for.
    pub fn set_delegation_woken(&self, worker: &str, seq: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE delegation_workers SET woken_seq = MAX(woken_seq, ?2) WHERE id = ?1",
            params![worker, i64::try_from(seq).unwrap_or(i64::MAX)],
        )?;
        Ok(())
    }

    /// Returns when `caller` was last shown a message.
    pub(super) fn last_presented(&self, caller: &WorkerId) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(presented_at), 0) FROM delegation_messages
             WHERE recipient_worker_id = ?1",
            params![caller.as_str()],
            |r| r.get(0),
        )?)
    }

    /// Reads the messages `ids` names, in that order.
    pub(super) fn named_units(&self, q: &PageQuery, ids: &[MessageId]) -> Result<InboxUnits> {
        let caller = q.filter.caller.as_str();
        let mut units = Vec::new();
        for id in ids {
            let row = self.delegation_message(id.as_str())?;
            let Some(seq) = row.and_then(|m| m.event_seq) else {
                continue;
            };
            units.extend(self.page_unit(seq, &HashSet::new(), caller, true, 0)?);
        }
        Ok(InboxUnits {
            units,
            high_water: 0,
            walk: None,
            unread: 0,
        })
    }

    /// Reads the messages of a messages-only page, going on with `walk` when one is under way.
    pub(super) fn inbox_units(
        &self,
        q: &PageQuery,
        root: &str,
        last: u64,
        walk: Option<InboxWalk>,
    ) -> Result<InboxUnits> {
        if let Some(walk) = walk {
            let rest = self.walk_units(q, root, last, walk)?;
            if !rest.units.is_empty() {
                return Ok(rest);
            }
        }
        let last = walk.map_or(last, |w| w.high_water);
        let high_water = last.max(self.inbox_high_water(q, root)?);
        if let Some(order) = q.order {
            let (part, from) = match order {
                InboxOrder::NewestFirst => (InboxPart::Newest, u64::MAX),
                InboxOrder::UnreadFirst => (InboxPart::Unread, 0),
            };
            let walk = InboxWalk {
                part,
                floor: last,
                high_water,
                read_until: seq_of(self.last_presented(&q.filter.caller)?),
            };
            return self.walk_units(q, root, from, walk);
        }
        let fresh_only = if q.after.is_none() {
            "AND m.acknowledged_at IS NULL"
        } else {
            ""
        };
        let sql = format!(
            "SELECT m.event_seq, m.sender_worker_id, 0 FROM delegation_messages m
             JOIN delegation_workers w ON w.id = m.sender_worker_id
             WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
               AND m.event_seq > ?3 {fresh_only}
             ORDER BY m.event_seq"
        );
        let from = sql_seq(last);
        let (units, unread) =
            self.collect_units(q, &sql, params![q.filter.caller.as_str(), root, from])?;
        Ok(InboxUnits {
            units,
            high_water,
            walk: None,
            unread,
        })
    }

    /// Reads what an ordered read has left after `last`.
    fn walk_units(
        &self,
        q: &PageQuery,
        root: &str,
        last: u64,
        walk: InboxWalk,
    ) -> Result<InboxUnits> {
        const READ: &str = "(m.presented_at IS NOT NULL AND m.presented_at <= ?6)";
        let (left, order) = match walk.part {
            InboxPart::Newest => ("m.event_seq < ?3".to_owned(), "m.event_seq DESC".to_owned()),
            InboxPart::Unread => (
                format!("({READ} OR m.event_seq > ?3)"),
                format!("{READ}, CASE WHEN {READ} THEN -m.event_seq ELSE m.event_seq END"),
            ),
            InboxPart::Read => (
                format!("{READ} AND m.event_seq < ?3"),
                "m.event_seq DESC".to_owned(),
            ),
        };
        let sql = format!(
            "SELECT m.event_seq, m.sender_worker_id, {READ} FROM delegation_messages m
             JOIN delegation_workers w ON w.id = m.sender_worker_id
             WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
               AND m.event_seq > ?4 AND m.event_seq <= ?5 AND {left}
             ORDER BY {order}"
        );
        let (units, unread) = self.collect_units(
            q,
            &sql,
            params![
                q.filter.caller.as_str(),
                root,
                sql_seq(last),
                sql_seq(walk.floor),
                sql_seq(walk.high_water),
                sql_seq(walk.read_until)
            ],
        )?;
        Ok(InboxUnits {
            units,
            high_water: walk.high_water,
            walk: Some(walk),
            unread,
        })
    }

    /// Reads the page's messages from `sql`, and how many of them were unread.
    fn collect_units(
        &self,
        q: &PageQuery,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<(Vec<PageUnit>, usize)> {
        let senders = senders(q);
        let caller = q.filter.caller.as_str();
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let (mut units, mut unread, mut bytes) = (Vec::new(), 0, 0usize);
        while let Some(row) = rows.next()? {
            let (seq, sender, read): (i64, String, bool) = (row.get(0)?, row.get(1)?, row.get(2)?);
            if !from_ours(&senders, &sender) {
                continue;
            }
            let Some(unit) = self.page_unit(seq, &HashSet::new(), caller, true, 0)? else {
                continue;
            };
            bytes = bytes.saturating_add(agent_core::text::json_len(&unit.value));
            units.push(unit);
            unread += usize::from(!read);
            if units.len() > q.max_events as usize
                || units.len() > 1 && bytes > q.max_bytes as usize
            {
                break;
            }
        }
        Ok((units, unread))
    }

    /// Returns the seq of the newest message in the page's inbox.
    fn inbox_high_water(&self, q: &PageQuery, root: &str) -> Result<u64> {
        let senders = senders(q);
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.sender_worker_id, MAX(m.event_seq) FROM delegation_messages m
             JOIN delegation_workers w ON w.id = m.sender_worker_id
             WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
             GROUP BY m.sender_worker_id",
        )?;
        let rows = stmt.query_map(params![q.filter.caller.as_str(), root], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?;
        let mut newest = 0;
        for row in rows {
            let (sender, seq) = row?;
            if from_ours(&senders, &sender) {
                newest = newest.max(seq_of(seq.unwrap_or(0)));
            }
        }
        Ok(newest)
    }
}

fn sql_seq(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

/// The senders a page is limited to, if it is.
fn senders(q: &PageQuery) -> Option<HashSet<&str>> {
    match (&q.filter.target, &q.filter.workers) {
        (Some(target), _) => Some([target.as_str()].into()),
        (None, workers) if !workers.is_empty() => {
            Some(workers.iter().map(WorkerId::as_str).collect())
        }
        _ => None,
    }
}

fn from_ours(senders: &Option<HashSet<&str>>, sender: &str) -> bool {
    senders.as_ref().is_none_or(|s| s.contains(sender))
}

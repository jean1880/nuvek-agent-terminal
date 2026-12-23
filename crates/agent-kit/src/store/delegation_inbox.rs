use std::collections::{HashMap, HashSet};

use agent_core::delegation::ids::{MessageId, WorkerId};
use agent_core::delegation::mailbox::MessageKind;
use agent_core::delegation::page::PageUnit;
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

/// The messages of an inbox page and the last seq of the whole inbox.
pub(super) struct InboxUnits {
    pub units: Vec<PageUnit>,
    pub high_water: u64,
    pub first_unacknowledged: Option<u64>,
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

    /// Records the newest message a worker was woken for.
    pub fn set_delegation_woken(&self, worker: &str, seq: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE delegation_workers SET woken_seq = MAX(woken_seq, ?2) WHERE id = ?1",
            params![worker, i64::try_from(seq).unwrap_or(i64::MAX)],
        )?;
        Ok(())
    }

    /// Reads the messages of a messages-only page, in the order it asks for.
    pub(super) fn inbox_units(&self, q: &PageQuery, root: &str, last: u64) -> Result<InboxUnits> {
        let caller = q.filter.caller.as_str();
        let senders: Option<HashSet<&str>> = match (&q.filter.target, &q.filter.workers) {
            (Some(target), _) => Some([target.as_str()].into()),
            (None, workers) if !workers.is_empty() => {
                Some(workers.iter().map(WorkerId::as_str).collect())
            }
            _ => None,
        };
        let from_ours = |sender: &str| senders.as_ref().is_none_or(|s| s.contains(sender));
        let mut high_water = last;
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT m.sender_worker_id, MAX(m.event_seq) FROM delegation_messages m
                 JOIN delegation_workers w ON w.id = m.sender_worker_id
                 WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
                 GROUP BY m.sender_worker_id",
            )?;
            let rows = stmt.query_map(params![caller, root], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (sender, seq) = row?;
                if from_ours(&sender) {
                    high_water = high_water.max(seq_of(seq.unwrap_or(0)));
                }
            }
        }
        let first_unacknowledged = {
            let mut stmt = self.conn.prepare_cached(
                "SELECT m.sender_worker_id, MIN(m.event_seq) FROM delegation_messages m
                 JOIN delegation_workers w ON w.id = m.sender_worker_id
                 WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
                   AND m.acknowledged_at IS NULL
                 GROUP BY m.sender_worker_id",
            )?;
            let rows = stmt.query_map(params![caller, root], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
            })?;
            let mut first: Option<u64> = None;
            for row in rows {
                let (sender, seq) = row?;
                if let Some(seq) = seq.filter(|_| from_ours(&sender)).map(seq_of) {
                    first = Some(first.map_or(seq, |f| f.min(seq)));
                }
            }
            first
        };
        let fresh_only = q.after.is_none() && q.order.is_none() && q.only.is_none();
        let order = match q.order {
            None => "m.event_seq",
            Some(InboxOrder::NewestFirst) => "m.event_seq DESC",
            Some(InboxOrder::UnreadFirst) => {
                "m.presented_at IS NOT NULL,
                 CASE WHEN m.presented_at IS NULL THEN m.event_seq ELSE -m.event_seq END"
            }
        };
        let unacknowledged = if fresh_only {
            "AND m.acknowledged_at IS NULL"
        } else {
            ""
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT m.event_seq, m.id, m.sender_worker_id FROM delegation_messages m
             JOIN delegation_workers w ON w.id = m.sender_worker_id
             WHERE m.recipient_worker_id = ?1 AND m.root_id = ?2 AND w.parent_id = ?1
               AND m.event_seq > ?3 {unacknowledged}
             ORDER BY {order}"
        ))?;
        let only: Option<HashSet<&str>> = q
            .only
            .as_ref()
            .map(|ids| ids.iter().map(MessageId::as_str).collect());
        let mut rows = stmt.query(params![
            caller,
            root,
            i64::try_from(last).unwrap_or(i64::MAX)
        ])?;
        let mut units = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            let (seq, id, sender): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let wanted = only.as_ref().is_none_or(|ids| ids.contains(id.as_str()));
            if !wanted || !from_ours(&sender) {
                continue;
            }
            let Some(unit) = self.page_unit(seq, &HashSet::new(), caller, true, 0)? else {
                continue;
            };
            bytes = bytes.saturating_add(agent_core::text::json_len(&unit.value));
            units.push(unit);
            if units.len() > q.max_events as usize || bytes > q.max_bytes as usize {
                break;
            }
        }
        Ok(InboxUnits {
            units,
            high_water,
            first_unacknowledged,
        })
    }
}

/// Returns the seq the cursor of an inbox page stands at.
pub(super) fn inbox_cursor(
    q: &PageQuery,
    last: u64,
    inbox: &InboxUnits,
    shown: Option<u64>,
    truncated: bool,
) -> u64 {
    if q.only.is_some() {
        return shown
            .or(inbox.first_unacknowledged.map(|seq| seq.saturating_sub(1)))
            .unwrap_or(inbox.high_water);
    }
    if q.order.is_none() && truncated {
        return shown.unwrap_or(last);
    }
    inbox.high_water
}

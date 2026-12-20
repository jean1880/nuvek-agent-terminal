//! Every image of a thread and of the delegated workers it started ([`Store::thread_images`]):
//! what its gallery lists. Read from the stored events, so nothing is missing because a view
//! replays only the newest part of a long history.

use std::collections::HashMap;

use agent_core::attachment::{refs_in, refs_of, AttachmentRef};
use agent_core::event::{Envelope, Event};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::{thread_dismissed_images_key, Result, Store, StoredEvent};

/// The most events read on each side of an image, and the most bytes of them. The cards around its
/// item, when they came earlier, have as many bytes again.
const AROUND_EVENTS: usize = 300;
const AROUND_BYTES: usize = 4 * 1024 * 1024;
/// How many cards an item may sit in, one inside the other, and still be found its place.
const AROUND_DEPTH: usize = 8;
/// How much of its title an enclosing card too large to show whole keeps.
const AROUND_TITLE: usize = 200;

/// The link that says which run event `e` of worker `w` belongs to: its own, or for one stored
/// without (streamed text, and images before they were linked) that of the thread's last linked
/// event, as the inspector's replay places it. An image's own link is only its own: it may be
/// stored once a later run began.
const RUN_LINK: &str = "l.worker_id = w.id AND l.event_seq = (
     SELECT own.event_seq FROM delegation_event_links own
     JOIN events o ON o.seq = own.event_seq
     WHERE own.worker_id = w.id AND own.event_seq <= e.seq AND o.thread_id = e.thread_id
       AND (own.event_seq = e.seq
            OR json_extract(o.envelope_json, '$.event.type') <> 'attachments')
     ORDER BY own.event_seq DESC LIMIT 1)";

/// The most images a thread keeps dismissed; past it the oldest dismissals are forgotten.
pub const MAX_DISMISSED_IMAGES: usize = 2000;

/// The process and run of a worker an event belongs to. A worker's item ids are its own and may
/// come again in another one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageRun {
    pub generation: u64,
    pub run: Option<String>,
}

/// Where an image's event is stored, for [`Store::events_around`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePlace {
    /// The thread holding it: a worker's hidden one for a worker's image.
    pub thread: String,
    pub seq: i64,
}

/// The delegated worker an image came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageWorker {
    pub id: String,
    pub name: String,
    /// `None` when nothing up to the event recorded one.
    pub run: Option<ImageRun>,
}

/// One image and the transcript item that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredImage {
    /// `None` when the thread's own agent or the user put it there.
    pub worker: Option<ImageWorker>,
    /// The stored id of the item holding it, in the worker's own ids for a worker's image.
    pub item: Option<String>,
    pub image: AttachmentRef,
    /// The driver key of the agent that was running, when the event recorded one.
    pub driver: Option<String>,
    pub place: ImagePlace,
}

/// The rows [`Store::thread_images`] reads, by `events_attachments`' own term.
fn thread_images_sql() -> String {
    format!(
        "SELECT e.thread_id, w.id, w.name, COALESCE(p.driver, w.driver), e.envelope_json,
                    e.seq, l.process_generation, l.run_id
             FROM events e
             LEFT JOIN provider_threads p ON p.id = e.provider_thread_id
             LEFT JOIN delegation_workers w
                 ON w.backing_thread_id = e.thread_id AND e.thread_id <> ?1
             LEFT JOIN delegation_event_links l ON {RUN_LINK}
             WHERE e.thread_id IN (
                 SELECT ?1
                 UNION SELECT c.backing_thread_id FROM delegation_workers c
                     JOIN delegation_roots r ON r.id = c.root_id
                     WHERE r.root_thread_id = ?1 AND c.backing_thread_id IS NOT NULL)
               AND instr(e.envelope_json, '\"attachments\"') > 0
             ORDER BY e.seq",
    )
}

impl Store {
    /// The images of `thread` and of every worker under it (a worker's own workers included, and
    /// closed ones), oldest first. An item's image is listed once, however often its event was
    /// stored (a queued message is started again when it is sent). One statement, so one
    /// snapshot. Run it through a store job, never on the main thread: it reads every event that
    /// could hold an image.
    pub fn thread_images(&self, thread: &str) -> Result<Vec<StoredImage>> {
        let mut stmt = self.conn.prepare(&thread_images_sql())?;
        let mut rows = stmt.query(params![thread])?;
        let mut seen: HashMap<(String, Option<ImageRun>, Option<String>, String), usize> =
            HashMap::new();
        let mut out: Vec<StoredImage> = Vec::new();
        while let Some(row) = rows.next()? {
            let json: String = row.get(4)?;
            // As plain JSON: a row this build cannot decode still shows its images.
            let Ok(value) = serde_json::from_str::<Value>(&json) else {
                continue;
            };
            let event = &value["event"];
            let refs = match event["type"].as_str() {
                Some("attachments") => refs_of(event.get("refs")),
                Some("item_started") => refs_in(event.get("input")),
                _ => continue,
            };
            if refs.is_empty() {
                continue;
            }
            let holder: String = row.get(0)?;
            let item = value["item"].as_str().map(str::to_owned);
            let worker = match row.get::<_, Option<String>>(1)? {
                Some(id) => Some(ImageWorker {
                    id,
                    name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    run: match row.get::<_, Option<i64>>(6)? {
                        Some(generation) => Some(ImageRun {
                            generation: u64::try_from(generation).unwrap_or(0),
                            run: row.get(7)?,
                        }),
                        None => None,
                    },
                }),
                None => None,
            };
            let driver: Option<String> = row.get(3)?;
            let seq: i64 = row.get(5)?;
            let run = worker.as_ref().and_then(|w| w.run.clone());
            for image in refs {
                let key = (holder.clone(), run.clone(), item.clone(), image.id.clone());
                if let Some(&at) = seen.get(&key) {
                    // Where it was sent, not where it was queued.
                    out[at].place.seq = seq;
                    continue;
                }
                seen.insert(key, out.len());
                out.push(StoredImage {
                    worker: worker.clone(),
                    item: item.clone(),
                    image,
                    driver: driver.clone(),
                    place: ImagePlace {
                        thread: holder.clone(),
                        seq,
                    },
                });
            }
        }
        Ok(out)
    }

    /// The stored conversation around an image: the events before and after it, oldest first,
    /// within bounds, led by the start of its item and of the cards that item sits in when they
    /// came earlier. With `run`, only that run's events: another run may use the same item ids. A row this build cannot read is passed over. Run
    /// it through a store job.
    pub fn events_around(
        &self,
        place: &ImagePlace,
        run: Option<&ImageRun>,
    ) -> Result<Vec<StoredEvent>> {
        let generation = run.map(|r| i64::try_from(r.generation).unwrap_or(i64::MAX));
        let run_id = run.and_then(|r| r.run.as_deref());
        // `?3` NULL: any run.
        let of_run = format!(
            "(?3 IS NULL OR EXISTS (
             SELECT 1 FROM delegation_workers w
             JOIN delegation_event_links l ON {RUN_LINK}
             WHERE w.backing_thread_id = e.thread_id
               AND l.process_generation = ?3 AND l.run_id IS ?4))"
        );
        let side = |upto: &str, order: &str| -> Result<Vec<StoredEvent>> {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT e.seq, p.driver, e.envelope_json FROM events e
                 LEFT JOIN provider_threads p ON p.id = e.provider_thread_id
                 WHERE e.thread_id = ?1 AND e.seq {upto} ?2 AND {of_run}
                 ORDER BY e.seq {order} LIMIT ?5"
            ))?;
            let mut rows = stmt.query(params![
                place.thread,
                place.seq,
                generation,
                run_id,
                AROUND_EVENTS as i64
            ])?;
            let (mut out, mut bytes) = (Vec::new(), 0usize);
            while let Some(row) = rows.next()? {
                let (seq, json): (i64, String) = (row.get(0)?, row.get(2)?);
                bytes = bytes.saturating_add(json.len());
                // The image's own event is always kept.
                if bytes > AROUND_BYTES && seq != place.seq {
                    break;
                }
                if let Ok(envelope) = serde_json::from_str(&json) {
                    out.push(StoredEvent {
                        seq,
                        driver: row.get(1)?,
                        envelope,
                    });
                }
            }
            Ok(out)
        };
        let mut out = side("<=", "DESC")?;
        out.reverse();
        let mut wanted = out
            .iter()
            .find(|e| e.seq == place.seq)
            .and_then(|e| e.envelope.item.clone());
        out.extend(side(">", "ASC")?);
        // The item may have started long before its image came, and so may the cards around it.
        let mut bytes = 0usize;
        for _ in 0..AROUND_DEPTH {
            let Some(item) = wanted.take() else { break };
            let parent_of = |e: &Envelope| match &e.event {
                Event::ItemStarted { parent, .. } if e.item.as_deref() == Some(item.as_str()) => {
                    Some(parent.clone())
                }
                _ => None,
            };
            if let Some(parent) = out.iter().find_map(|e| parent_of(&e.envelope)) {
                wanted = parent;
                continue;
            }
            let first = out.first().map_or(place.seq, |e| e.seq);
            let start = self
                .conn
                .query_row(
                    &format!(
                        "SELECT e.seq, p.driver, e.envelope_json FROM events e
                         LEFT JOIN provider_threads p ON p.id = e.provider_thread_id
                         WHERE e.thread_id = ?1 AND e.seq < ?2 AND {of_run}
                           AND json_extract(e.envelope_json, '$.item') = ?5
                           AND json_extract(e.envelope_json, '$.event.type') = 'item_started'
                         ORDER BY e.seq DESC LIMIT 1"
                    ),
                    params![place.thread, first, generation, run_id, item],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((seq, driver, json)) = start else {
                break;
            };
            let Ok(mut envelope) = serde_json::from_str::<Envelope>(&json) else {
                break;
            };
            let mut size = json.len();
            if bytes.saturating_add(size) > AROUND_BYTES {
                // Too large to show whole: the card keeps its place and its name.
                envelope.raw = None;
                if let Event::ItemStarted { input, title, .. } = &mut envelope.event {
                    *input = None;
                    *title = agent_core::text::truncate_bytes(title, AROUND_TITLE).to_owned();
                }
                size = serde_json::to_vec(&envelope)?.len();
                if bytes.saturating_add(size) > AROUND_BYTES {
                    break;
                }
            }
            bytes += size;
            wanted = parent_of(&envelope).flatten();
            out.insert(
                0,
                StoredEvent {
                    seq,
                    driver,
                    envelope,
                },
            );
        }
        Ok(out)
    }
}

impl Store {
    /// The images the user took off `thread`'s Images page, in the order they were dismissed:
    /// strings the view makes to tell one image from another, kept as given. An unreadable value
    /// is none.
    pub fn dismissed_images(&self, thread: &str) -> Result<Vec<String>> {
        Ok(self
            .meta(&thread_dismissed_images_key(thread))?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default())
    }

    /// Replaces `thread`'s dismissed images with `keys` (the newest [`MAX_DISMISSED_IMAGES`]);
    /// none removes the value. Removed with the thread.
    pub fn set_dismissed_images(&self, thread: &str, keys: &[String]) -> Result<()> {
        let key = thread_dismissed_images_key(thread);
        if keys.is_empty() {
            return self.delete_meta(&key);
        }
        let keep = &keys[keys.len().saturating_sub(MAX_DISMISSED_IMAGES)..];
        let json = serde_json::to_string(keep)
            .map_err(|e| super::StoreError::Failed(format!("dismissed images: {e}")))?;
        self.set_meta(&key, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::attachment::{user_message_input, AttachmentKind, Origin};
    use agent_core::event::{Envelope, Event, ItemKind, StreamKind};

    fn image(c: char, origin: Origin) -> AttachmentRef {
        AttachmentRef {
            id: c.to_string().repeat(64),
            kind: AttachmentKind::Image,
            mime: "image/png".into(),
            width: 10,
            height: 10,
            bytes: 10,
            name: None,
            origin,
        }
    }

    fn shown(item: &str, c: char) -> Envelope {
        Envelope::new(Event::Attachments {
            refs: vec![image(c, Origin::AgentShown)],
        })
        .item(item)
    }

    /// A store with a root thread and one worker under it (`w_kid`): the two threads' ids.
    fn worker_store() -> (Store, String, String) {
        let s = Store::open_in_memory().expect("open");
        let root = s.create_thread("/w", Some("root")).expect("root");
        let kid = s.create_thread("/w", Some("kid")).expect("kid");
        s.conn
            .execute_batch(&format!(
                "BEGIN;
                 INSERT INTO delegation_roots (id, root_thread_id, root_worker_id, task_state,
                     policy_json, continuation_budget, created_at, updated_at)
                     VALUES ('r1', '{root}', 'w_root', 'active', '{{}}', 3, 1, 2);
                 INSERT INTO delegation_workers (id, root_id, parent_id, origin, depth, name,
                     driver, profile_id, launch_json, backing_thread_id, state, workspace_json,
                     delegation_status, created_at, updated_at)
                     VALUES ('w_root', 'r1', NULL, 'root', 0, 'root', 'claude', 'p', '{{}}', NULL,
                             'running', '{{}}', 'available', 1, 2),
                            ('w_kid', 'r1', 'w_root', 'supervised', 1, 'kid', 'codex', 'p', '{{}}',
                             '{kid}', 'closed', '{{}}', 'available', 1, 2);
                 COMMIT;"
            ))
            .expect("workers");
        (s, root, kid)
    }

    /// Links the newest event to the worker's run of process `generation`.
    fn link_last(s: &Store, generation: i64) {
        s.conn
            .execute(
                "INSERT INTO delegation_event_links (event_seq, worker_id, root_id, run_id,
                     category, process_generation)
                 SELECT MAX(seq), 'w_kid', 'r1', NULL, 'activity', ?1 FROM events",
                params![generation],
            )
            .expect("link");
    }

    #[test]
    fn attachment_reads_go_through_the_partial_index() {
        let s = Store::open_in_memory().expect("open");
        s.ensure_attachment_index().expect("index");
        for sql in [
            thread_images_sql(),
            crate::store::ATTACHMENT_ROWS_SQL.into(),
        ] {
            let mut stmt = s
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            let values = vec!["x"; stmt.parameter_count()];
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(values), |r| r.get(3))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("plan");
            assert!(
                plan.iter().any(|step| step.contains("events_attachments")),
                "{plan:#?}"
            );
        }
    }

    #[test]
    fn a_threads_images_include_its_workers_and_nobody_elses() {
        let s = Store::open_in_memory().expect("open");
        let root = s.create_thread("/w", Some("root")).expect("root");
        let kid = s.create_thread("/w", Some("kid")).expect("kid");
        let grandkid = s.create_thread("/w", Some("grandkid")).expect("grandkid");
        let other = s.create_thread("/w", Some("other")).expect("other");
        s.conn
            .execute_batch(&format!(
                "BEGIN;
                 INSERT INTO delegation_roots (id, root_thread_id, root_worker_id, task_state,
                     policy_json, continuation_budget, created_at, updated_at)
                     VALUES ('r1', '{root}', 'w_root', 'active', '{{}}', 3, 1, 2);
                 INSERT INTO delegation_workers (id, root_id, parent_id, origin, depth, name,
                     driver, profile_id, launch_json, backing_thread_id, state, workspace_json,
                     delegation_status, created_at, updated_at)
                     VALUES ('w_root', 'r1', NULL, 'root', 0, 'root', 'claude', 'p', '{{}}', NULL,
                             'running', '{{}}', 'available', 1, 2),
                            ('w_kid', 'r1', 'w_root', 'supervised', 1, 'kid', 'codex', 'p', '{{}}',
                             '{kid}', 'closed', '{{}}', 'available', 1, 2),
                            ('w_grand', 'r1', 'w_kid', 'supervised', 2, 'grand', 'claude', 'p',
                             '{{}}', '{grandkid}', 'running', '{{}}', 'available', 1, 2);
                 COMMIT;"
            ))
            .expect("workers");
        let append = |thread: &str, env: &Envelope| {
            s.append_event(thread, None, env).expect("append");
        };
        let message = |queued| {
            Envelope::item_started(
                "u",
                ItemKind::UserMessage,
                "look",
                user_message_input(queued, &[image('a', Origin::User)]),
                None,
            )
        };
        append(&root, &message(true));
        append(&kid, &shown("card", 'b'));
        // The queued message is sent: started again, but the same image of the same item.
        append(&root, &message(false));
        append(&other, &shown("card", 'c'));
        append(&grandkid, &shown("card", 'd'));
        // The same image in another item is another place to look at.
        append(&root, &shown("reply", 'b'));
        // The word alone is not an image.
        append(
            &root,
            &Envelope::item_started("t", ItemKind::Command, "\"attachments\"", None, None),
        );

        let found = s.thread_images(&root).expect("images");
        let got: Vec<_> = found
            .iter()
            .map(|i| {
                (
                    i.worker.as_ref().map(|w| w.name.as_str()),
                    i.item.as_deref().unwrap_or_default(),
                    &i.image.id[..1],
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (None, "u", "a"),
                (Some("kid"), "card", "b"),
                (Some("grand"), "card", "d"),
                (None, "reply", "b"),
            ]
        );
        assert_eq!(found[1].driver.as_deref(), Some("codex"));
        assert_eq!(found[1].worker.as_ref().expect("worker").id, "w_kid");
        assert!(s.thread_images("gone").expect("none").is_empty());
        // The queued message is listed where it was sent.
        let sent = s.events(&root, None, 10).expect("events")[1].0;
        assert_eq!(
            found[0].place,
            ImagePlace {
                thread: root.clone(),
                seq: sent
            }
        );
    }

    /// A worker's two runs may use the same item id for the same image: both are listed, and
    /// each one's surroundings are its own run's. Only the item's start is linked to its run, as
    /// for an image stored before images were linked, and for streamed text always.
    #[test]
    fn each_run_keeps_its_own_image_and_surroundings() {
        let (s, root, kid) = worker_store();
        for generation in [1, 2] {
            for env in [
                Envelope::item_started(
                    "card",
                    ItemKind::FileRead,
                    format!("run {generation}"),
                    None,
                    None,
                ),
                Envelope::new(Event::ContentDelta {
                    stream: StreamKind::Assistant,
                    text: "said".into(),
                })
                .item("reply"),
                shown("card", 'a'),
            ] {
                s.append_event(&kid, None, &env).expect("append");
                if !matches!(env.event, Event::ItemStarted { .. }) {
                    continue;
                }
                link_last(&s, generation);
            }
        }
        let found = s.thread_images(&root).expect("images");
        assert_eq!(found.len(), 2, "{found:?}");
        for (image, generation) in found.iter().zip([1, 2]) {
            let run = image.worker.as_ref().expect("worker").run.clone();
            assert_eq!(
                run,
                Some(ImageRun {
                    generation,
                    run: None
                })
            );
            let around = s
                .events_around(&image.place, run.as_ref())
                .expect("surroundings");
            assert_eq!(around.len(), 3);
            assert!(matches!(
                around[1].envelope.event,
                Event::ContentDelta { .. }
            ));
            assert!(matches!(
                &around[0].envelope.event,
                Event::ItemStarted { title, .. } if *title == format!("run {generation}")
            ));
        }
        let all = s.events_around(&found[1].place, None).expect("any run");
        assert_eq!(all.len(), 6);
    }

    /// An image stored once its worker's next run began is still its own run's, and the events
    /// after it are the next run's.
    #[test]
    fn a_late_image_is_its_own_runs_and_moves_nothing_else() {
        let (s, root, kid) = worker_store();
        let start = |generation: i64| {
            Envelope::item_started(
                "card",
                ItemKind::FileRead,
                format!("run {generation}"),
                None,
                None,
            )
        };
        let said = Envelope::new(Event::ContentDelta {
            stream: StreamKind::Assistant,
            text: "said".into(),
        })
        .item("reply");
        for (env, link) in [
            (start(1), Some(1)),
            (start(2), Some(2)),
            (shown("card", 'a'), Some(1)),
            (said, None),
            (shown("card", 'a'), Some(2)),
        ] {
            s.append_event(&kid, None, &env).expect("append");
            if let Some(generation) = link {
                link_last(&s, generation);
            }
        }
        let found = s.thread_images(&root).expect("images");
        let around = |i: usize| -> Vec<&'static str> {
            let run = found[i].worker.as_ref().expect("worker").run.clone();
            assert_eq!(run.as_ref().expect("run").generation, i as u64 + 1);
            s.events_around(&found[i].place, run.as_ref())
                .expect("around")
                .iter()
                .map(|e| match &e.envelope.event {
                    Event::ItemStarted { .. } => "start",
                    Event::ContentDelta { .. } => "text",
                    Event::Attachments { .. } => "image",
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(found.len(), 2);
        assert_eq!(around(0), ["start", "image"]);
        assert_eq!(around(1), ["start", "text", "image"]);
    }

    /// The surroundings are bounded on both sides, and still lead with the item's start and the
    /// card it sits in, however long ago those came.
    #[test]
    fn the_surroundings_are_bounded_and_hold_the_items_start() {
        let s = Store::open_in_memory().expect("open");
        let root = s.create_thread("/w", Some("root")).expect("root");
        let start = |id: &str, parent: Option<&str>| {
            Envelope::item_started(id, ItemKind::Subagent, id, None, parent)
        };
        let append = |env: &Envelope| {
            s.append_event(&root, None, env).expect("append");
        };
        append(&start("unrelated", None));
        append(&start("agent", None));
        append(&start("read", Some("agent")));
        for i in 0..AROUND_EVENTS + 20 {
            append(&start(&format!("before{i}"), None));
        }
        append(&shown("read", 'a'));
        for i in 0..AROUND_EVENTS + 20 {
            append(&start(&format!("after{i}"), None));
        }
        let found = s.thread_images(&root).expect("images");
        let around = s.events_around(&found[0].place, None).expect("around");
        assert_eq!(around.len(), 2 * AROUND_EVENTS + 2);
        let item = |i: usize| around[i].envelope.item.as_deref();
        assert_eq!((item(0), item(1)), (Some("agent"), Some("read")));
        assert!(around.iter().any(|e| e.seq == found[0].place.seq));
        assert!(around.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    /// An event past the byte bound is left out on either side, and an enclosing card past it
    /// keeps its place without its input.
    #[test]
    fn the_surroundings_are_bounded_in_bytes() {
        let s = Store::open_in_memory().expect("open");
        let root = s.create_thread("/w", Some("root")).expect("root");
        let start = |id: &str, size: usize, parent: Option<&str>| {
            let input = serde_json::json!({ "text": "x ".repeat(size / 2) });
            let title = format!("{id} {}", "t ".repeat(size / 2));
            let env = Envelope::item_started(id, ItemKind::Subagent, title, Some(input), parent);
            s.append_event(&root, None, &env).expect("append");
        };
        start("agent", AROUND_BYTES, None);
        start("read", 10, Some("agent"));
        start("before", AROUND_BYTES, None);
        s.append_event(&root, None, &shown("read", 'a'))
            .expect("append");
        start("after", AROUND_BYTES, None);
        let found = s.thread_images(&root).expect("images");
        let around = s.events_around(&found[0].place, None).expect("around");
        let items: Vec<_> = around
            .iter()
            .map(|e| e.envelope.item.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(items, ["agent", "read", "read"]);
        let card = |i: usize| match &around[i].envelope.event {
            Event::ItemStarted { input, title, .. } => (input.is_some(), title.len()),
            other => panic!("{other:?}"),
        };
        assert_eq!(card(0), (false, AROUND_TITLE));
        assert_eq!(card(1), (true, "read ".len() + 10));
    }

    #[test]
    fn dismissed_images_are_kept_per_thread_capped_and_go_with_it() {
        let s = Store::open_in_memory().expect("open");
        let (a, b) = (
            s.create_thread("/w", Some("a")).expect("a"),
            s.create_thread("/w", Some("b")).expect("b"),
        );
        assert!(s.dismissed_images(&a).unwrap().is_empty());
        let keys = vec!["x\u{1f}1".to_owned(), "y".to_owned()];
        s.set_dismissed_images(&a, &keys).unwrap();
        assert_eq!(s.dismissed_images(&a).unwrap(), keys);
        assert!(s.dismissed_images(&b).unwrap().is_empty());
        // Past the cap the oldest go.
        let many: Vec<String> = (0..MAX_DISMISSED_IMAGES + 3)
            .map(|i| i.to_string())
            .collect();
        s.set_dismissed_images(&b, &many).unwrap();
        let kept = s.dismissed_images(&b).unwrap();
        assert_eq!((kept.len(), kept[0].as_str()), (MAX_DISMISSED_IMAGES, "3"));
        // Nothing left removes the value; a thread's deletion removes it too.
        s.set_dismissed_images(&b, &[]).unwrap();
        assert_eq!(s.meta(&thread_dismissed_images_key(&b)).unwrap(), None);
        s.delete_thread(&a).unwrap();
        assert_eq!(s.meta(&thread_dismissed_images_key(&a)).unwrap(), None);
        assert!(s.dismissed_images(&a).unwrap().is_empty());
    }
}

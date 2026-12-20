//! The images a user took off a thread's Images page: how one is told from another in the store
//! ([`key`]), which of a list are still shown ([`visible`]), and the smallest edits that turn
//! the list a grid draws into a new one ([`splices`]), so a dismissal or a restore does not
//! rebuild the page.

use std::collections::HashSet;

use super::model::ThreadImage;

/// An image's identity in the stored dismissed set: the same one the gallery finds an image by
/// (worker, run, item and image together; a worker's item ids may come again in another run).
pub fn key(t: &ThreadImage) -> String {
    const SEP: char = '\u{1f}';
    let (generation, run) = t
        .run
        .as_ref()
        .map(|r| (r.generation.to_string(), r.run.clone().unwrap_or_default()))
        .unwrap_or_default();
    [
        t.worker.as_deref().unwrap_or_default(),
        &generation,
        &run,
        t.item.as_deref().unwrap_or_default(),
        &t.image.id,
    ]
    .join(&SEP.to_string())
}

/// What of `all` is not in `dismissed`, in order.
pub fn visible(all: &[ThreadImage], dismissed: &[String]) -> Vec<ThreadImage> {
    if dismissed.is_empty() {
        return all.to_vec();
    }
    let gone: HashSet<&str> = dismissed.iter().map(String::as_str).collect();
    all.iter()
        .filter(|t| !gone.contains(key(t).as_str()))
        .cloned()
        .collect()
}

/// How many of `dismissed` are images of `all`: the ones to offer back.
pub fn present(all: &[ThreadImage], dismissed: &[String]) -> usize {
    let there: HashSet<String> = all.iter().map(key).collect();
    dismissed
        .iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|k| there.contains(*k))
        .count()
}

/// One edit of a list: at `at`, remove `removed` items, then insert `added`.
#[derive(Debug, PartialEq)]
pub struct Splice {
    pub at: usize,
    pub removed: usize,
    pub added: Vec<ThreadImage>,
}

/// Edits that, applied one after another to `old`, give `new`: what is in both stays, so what
/// the user scrolled to and focused is not rebuilt. Runs of new items go in as one edit.
pub fn splices(old: &[ThreadImage], new: &[ThreadImage]) -> Vec<Splice> {
    let mut left: HashSet<String> = old.iter().map(key).collect();
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            left.remove(&key(&old[i]));
            (i, j) = (i + 1, j + 1);
        } else if j < new.len() && !left.contains(&key(&new[j])) {
            let from = j;
            while j < new.len() && !left.contains(&key(&new[j])) {
                j += 1;
            }
            out.push(Splice {
                at: from,
                removed: 0,
                added: new[from..j].to_vec(),
            });
        } else {
            left.remove(&key(&old[i]));
            out.push(Splice {
                at: j,
                removed: 1,
                added: Vec::new(),
            });
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::image_gallery::tests::shot;
    use super::*;
    use agent_kit::store::ImageRun;

    /// Applies `edits` to `old`.
    fn apply(old: &[ThreadImage], edits: Vec<Splice>) -> Vec<ThreadImage> {
        let mut list = old.to_vec();
        for e in edits {
            list.splice(e.at..e.at + e.removed, e.added);
        }
        list
    }

    #[test]
    fn an_image_is_told_by_worker_run_item_and_image() {
        let a = shot(None, "a", 'e');
        let b = shot(Some("w"), "a", 'e');
        let c = ThreadImage {
            run: Some(ImageRun {
                generation: 2,
                run: Some("r".into()),
            }),
            ..b.clone()
        };
        let keys = [&a, &b, &c, &shot(None, "b", 'e'), &shot(None, "a", 'f')].map(key);
        let unique: HashSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        assert_eq!(key(&a), key(&shot(None, "a", 'e')));
    }

    #[test]
    fn dismissed_images_are_left_out_and_counted_when_there() {
        let all = [
            shot(None, "a", 'e'),
            shot(None, "b", 'e'),
            shot(None, "c", 'e'),
        ];
        let gone = vec![key(&all[1]), "elsewhere".to_owned(), key(&all[1])];
        assert_eq!(visible(&all, &[]), all);
        assert_eq!(visible(&all, &gone), [all[0].clone(), all[2].clone()]);
        assert_eq!(present(&all, &gone), 1);
        assert_eq!(present(&all, &[]), 0);
    }

    #[test]
    fn the_edits_between_two_lists_keep_what_both_hold() {
        let img = |n: usize| shot(None, &format!("i{n}"), 'a');
        let list = |ns: &[usize]| ns.iter().map(|n| img(*n)).collect::<Vec<_>>();
        let cases: [(&[usize], &[usize], usize); 7] = [
            (&[], &[1, 2], 1),
            (&[1, 2], &[], 2),
            (&[2, 3], &[0, 1, 2, 3], 1),
            (&[0, 1, 2, 3], &[0, 2, 3], 1),
            (&[0, 2, 3], &[0, 1, 2, 3], 1),
            (&[0, 1, 2], &[2, 1, 0], 3),
            (&[1, 2], &[1, 2], 0),
        ];
        for (old, new, edits) in cases {
            let found = splices(&list(old), &list(new));
            assert_eq!(found.len(), edits, "{old:?} -> {new:?}");
            assert_eq!(apply(&list(old), found), list(new), "{old:?} -> {new:?}");
        }
        // A changed image under the same key is replaced.
        let (old, mut new) = (list(&[1]), list(&[1]));
        new[0].agent = Some("x".into());
        assert_eq!(apply(&old, splices(&old, &new)), new);
    }
}

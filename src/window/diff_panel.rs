//! The per-tab diff panel: a view of what changed in the tab's repository — uncommitted, over
//! the last turn, or since the tab opened. It writes nothing itself: on Uncommitted its rows have
//! tick boxes and its "Commit…" bar hands the ticked files to the window, which commits them
//! after the user confirms.
//!
//! The changed files are listed under a header per folder, each file a
//! collapsed row (name and `+3 −1`) that expands to its own diff, so the diffs
//! are separate and explored one at a time. A file's diff view is built the
//! first time it is expanded: a large change set lists instantly.
//!
//! This module only builds and fills widgets. The diff itself comes from
//! [`crate::git::tab_diff`], run off the main thread by the window, and the
//! text logic (classifying, splitting by file, grouping by folder) is in
//! [`crate::diff`].

use crate::diff::{DiffBase, LineKind};
use crate::diff_tool::DiffTools;
use crate::editor_tool::EditorTools;
use crate::git::{DiffOutcome, TabDiff};
use crate::theme::DiffColours;
use adw::prelude::*;
use agent_kit::commit::InProgress;
use agent_kit::github::{PrOutcome, PrState, PushState};
use gtk4::glib;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;

mod review;
pub(crate) use review::count_words;

/// Narrowest width the panel remembers being dragged to.
pub const MIN_WIDTH: i32 = 220;

const TAG_ADDED: &str = "added";
const TAG_REMOVED: &str = "removed";
const TAG_HUNK: &str = "hunk";
const TAG_META: &str = "meta";
const TAG_FILE: &str = "file";

/// CSS class of every diff view, styled by [`apply_view_colours`].
const VIEW_CLASS: &str = "agent-diff-view";

thread_local! {
    /// One provider for every panel: the theme is global, so they all share
    /// its colours. GTK objects stay on the main thread, hence thread-local.
    static VIEW_CSS: (gtk4::CssProvider, Cell<bool>) =
        (gtk4::CssProvider::new(), Cell::new(false));
    /// Read-only diff views built outside a panel (the compare window), kept weakly so a
    /// theme change recolours live ones without capturing a stale `DiffColours` snapshot.
    static READ_ONLY_VIEWS: RefCell<Vec<glib::WeakRef<gtk4::TextView>>> =
        const { RefCell::new(Vec::new()) };
}

/// Re-paints live read-only diff views when the palette changes.
fn recolour_read_only() {
    let colours = crate::theme::Theme::diff_colours(crate::palette::in_effect());
    apply_view_colours(&colours);
    READ_ONLY_VIEWS.with(|all| {
        let mut all = all.borrow_mut();
        all.retain(|v| v.upgrade().is_some());
        for view in all.iter().filter_map(glib::WeakRef::upgrade) {
            colour_tags(&view, &colours);
        }
    });
}

/// Paints diff views with the terminal's background and text colours, so
/// the panel reads as part of the terminal whatever the desktop's own light
/// or dark style.
fn apply_view_colours(colours: &DiffColours) {
    let css = format!(
        ".{VIEW_CLASS}, .{VIEW_CLASS} text {{ background-color: {}; color: {}; }}",
        colours.background, colours.text
    );
    VIEW_CSS.with(|(provider, installed)| {
        provider.load_from_data(&css);
        if !installed.get() {
            if let Some(display) = gtk4::gdk::Display::default() {
                gtk4::style_context_add_provider_for_display(
                    &display,
                    provider,
                    gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
                installed.set(true);
            }
        }
    });
}

/// Gives `view`'s line tags the diff colours.
fn colour_tags(view: &gtk4::TextView, colours: &DiffColours) {
    let table = view.buffer().tag_table();
    for (name, colour) in [
        (TAG_ADDED, &colours.added),
        (TAG_REMOVED, &colours.removed),
        (TAG_HUNK, &colours.hunk),
        (TAG_META, &colours.meta),
        (TAG_FILE, &colours.file),
    ] {
        if let Some(tag) = table.lookup(name) {
            tag.set_foreground_rgba(Some(colour));
        }
    }
}

/// A read-only view of one file's diff, each line coloured by its kind.
fn file_view(text: &str, colours: &DiffColours) -> gtk4::TextView {
    let view = gtk4::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk4::WrapMode::None)
        .left_margin(6)
        .right_margin(6)
        .top_margin(4)
        .bottom_margin(4)
        .build();
    // Added, not set through the builder: `css_classes` replaces the list,
    // and with it the `monospace` class that `.monospace(true)` put there.
    view.add_css_class(VIEW_CLASS);
    let buffer = view.buffer();
    for name in [TAG_ADDED, TAG_REMOVED, TAG_HUNK, TAG_META, TAG_FILE] {
        buffer.create_tag(Some(name), &[]);
    }
    if let Some(tag) = buffer.tag_table().lookup(TAG_FILE) {
        tag.set_weight(700);
    }
    colour_tags(&view, colours);
    buffer.set_text(text.strip_suffix('\n').unwrap_or(text));
    for (line, kind) in crate::diff::classify(text).into_iter().enumerate() {
        let tag = match kind {
            LineKind::Added => TAG_ADDED,
            LineKind::Removed => TAG_REMOVED,
            LineKind::Hunk => TAG_HUNK,
            LineKind::Meta => TAG_META,
            LineKind::File => TAG_FILE,
            LineKind::Context => continue,
        };
        let Ok(line) = i32::try_from(line) else {
            break;
        };
        if let Some(start) = buffer.iter_at_line(line) {
            let mut end = start;
            end.forward_to_line_end();
            buffer.apply_tag_by_name(tag, &start, &end);
        }
    }
    view
}

/// Each listed file's diff text, by `diff.stats` index, with why it shows none when it has none
/// (`too_large` when the whole diff was too large to fetch). Chunk `i` is `stats[i]`'s: git
/// writes `--numstat` and the patch in the same order. A diff cut short has fewer chunks than
/// files; a too-large one has none.
fn file_texts(diff: &TabDiff, too_large: &'static str) -> Vec<(String, Option<&'static str>)> {
    let chunks: Vec<&str> = if diff.too_large {
        Vec::new()
    } else {
        crate::diff::split_by_file(&diff.text)
    };
    let cut_short = !diff.too_large && diff.omitted_lines > 0;
    (0..diff.stats.len())
        .map(|i| {
            let text = chunks.get(i).copied().unwrap_or_default().to_owned();
            let why_hidden = if diff.too_large {
                Some(too_large)
            } else if text.is_empty() && cut_short {
                Some("Not shown: the diff was cut short before this file.")
            } else if text.is_empty() {
                Some("No text diff for this file.")
            } else {
                None
            };
            (text, why_hidden)
        })
        .collect()
}

/// The heading over a folder's files; `first` has no space above it.
fn folder_header(folder: &str, first: bool) -> gtk4::Label {
    let heading = if folder.is_empty() {
        "Repository root".to_owned()
    } else {
        format!("{folder}/")
    };
    gtk4::Label::builder()
        .label(heading)
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::Start)
        .tooltip_text(folder)
        .margin_top(if first { 0 } else { 8 })
        .css_classes(["heading", "dim-label"])
        .build()
}

/// What is said under the file list of a diff not shown whole.
fn diff_note(diff: &TabDiff) -> Option<String> {
    if diff.too_large {
        let (_, added, deleted) = crate::diff::totals(&diff.stats);
        Some(format!(
            "This diff is too large to show ({} changed lines). The file list above is complete.",
            added + deleted
        ))
    } else if diff.omitted_lines > 0 {
        Some(format!(
            "… diff truncated: {} more lines not shown",
            diff.omitted_lines
        ))
    } else {
        None
    }
}

/// A read-only list of `diff`'s files, laid out as the panel lays them out (a heading per
/// folder, a collapsed row per file, its diff built when first expanded), with nothing to act
/// on: no tick boxes, tools, editor or comments. For a diff shown outside a thread's panel (the
/// compare window); follows the active palette dynamically.
pub(crate) fn read_only_files(diff: &TabDiff) -> gtk4::Box {
    files_list(diff, &|_, _| Vec::new())
}

/// [`read_only_files`] with `actions` after each row's name: the widgets it gives for the file and its diff text.
fn files_list(
    diff: &TabDiff,
    actions: &dyn Fn(&crate::diff::FileStat, &str) -> Vec<gtk4::Widget>,
) -> gtk4::Box {
    crate::palette::on_change(recolour_read_only);
    let colours = crate::theme::Theme::diff_colours(crate::palette::in_effect());
    apply_view_colours(&colours);
    let list = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .css_classes(["diff-files"])
        .build();
    let texts = file_texts(diff, "Not shown: the diff is too large.");
    let mut first = true;
    for (folder, files) in crate::diff::group_by_folder(&diff.stats) {
        list.append(&folder_header(&folder, first));
        first = false;
        for index in files {
            let stat = &diff.stats[index];
            let (text, why_hidden) = texts[index].clone();
            let label = gtk4::Label::builder()
                .label(crate::diff::file_label(stat))
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk4::pango::EllipsizeMode::Middle)
                .tooltip_text(stat.path.as_str())
                .build();
            let title = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
            title.append(&label);
            for action in actions(stat, &text) {
                title.append(&action);
            }
            let expander = gtk4::Expander::builder()
                .label_widget(&title)
                .margin_start(8)
                .build();
            expander.add_css_class("diff-file");
            expander.connect_expanded_notify(move |expander| {
                if !expander.is_expanded() || expander.child().is_some() {
                    return;
                }
                let child: gtk4::Widget = match why_hidden {
                    Some(why) => gtk4::Label::builder()
                        .label(why)
                        .xalign(0.0)
                        .wrap(true)
                        .margin_start(6)
                        .css_classes(["dim-label"])
                        .build()
                        .upcast(),
                    None => {
                        let colours =
                            crate::theme::Theme::diff_colours(crate::palette::in_effect());
                        let view = file_view(&text, &colours);
                        READ_ONLY_VIEWS.with(|all| {
                            let mut all = all.borrow_mut();
                            all.push(view.downgrade());
                            if all.len() >= 64 && all.len().is_power_of_two() {
                                all.retain(|v| v.upgrade().is_some());
                            }
                        });
                        gtk4::ScrolledWindow::builder()
                            .hscrollbar_policy(gtk4::PolicyType::Automatic)
                            .vscrollbar_policy(gtk4::PolicyType::Never)
                            .propagate_natural_height(true)
                            .child(&view)
                            .build()
                            .upcast()
                    }
                };
                expander.set_child(Some(&child));
            });
            list.append(&expander);
        }
    }
    if let Some(note) = diff_note(diff) {
        list.append(
            &gtk4::Label::builder()
                .label(note)
                .xalign(0.0)
                .wrap(true)
                .margin_top(6)
                .css_classes(["dim-label"])
                .build(),
        );
    }
    list
}

/// What a Ctrl+click on `row` of a file's diff opens: the file at the row's line in the new
/// file ([`crate::diff::new_line_at`]: an added or context row is its own line, a removed row or
/// a hunk header the nearest one). `None` for a row with no line in the new file (the file
/// header, a deleted file, a row past what was shown): such a click opens nothing rather than
/// guessing, and stays a plain click.
fn ctrl_click_edit(text: &str, path: &str, row: usize) -> Option<EditFile> {
    Some(EditFile {
        path: path.to_owned(),
        line: Some(crate::diff::new_line_at(text, row)?),
        worktree: None,
    })
}

/// Ctrl+click on a row of `view` (the diff `text` of `path`) opens the file in the editor at
/// that row's line; a plain click still selects text. A click on a row with no line is left to
/// the view.
fn open_at_ctrl_click(
    view: &gtk4::TextView,
    text: &str,
    path: &str,
    edit: &Rc<RefCell<Option<EditHandler>>>,
) {
    let click = gtk4::GestureClick::new();
    click.set_button(gtk4::gdk::BUTTON_PRIMARY);
    // Before the view's own gesture, so a claimed Ctrl+click never starts a selection.
    click.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let (text, path, edit) = (text.to_owned(), path.to_owned(), Rc::clone(edit));
    click.connect_pressed(move |gesture, presses, x, y| {
        if presses != 1
            || !gesture
                .current_event_state()
                .contains(gtk4::gdk::ModifierType::CONTROL_MASK)
        {
            return;
        }
        let Some(view) = gesture.widget().and_downcast::<gtk4::TextView>() else {
            return;
        };
        let (bx, by) =
            view.window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
        let Some(row) = view
            .iter_at_location(bx, by)
            .and_then(|at| usize::try_from(at.line()).ok())
        else {
            return;
        };
        let (Some(file), Some(handler)) =
            (ctrl_click_edit(&text, &path, row), edit.borrow().clone())
        else {
            return;
        };
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        handler(file);
    });
    view.add_controller(click);
}

/// What the "Open a PR" bar says and offers for a branch's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrWords {
    /// The line beside the button: where the branch would go, and what is missing.
    pub status: String,
    pub button: &'static str,
    /// Whether the button can be pressed.
    pub enabled: bool,
}

/// The bar's words for `outcome` (the result of `agent_kit::github::pr_state`). Three states,
/// never two: ready, not possible here (and why), and could not be read.
pub fn pr_words(outcome: &Result<PrOutcome, String>) -> PrWords {
    let off = |status: String| PrWords {
        status,
        button: "Open a PR",
        enabled: false,
    };
    let state = match outcome {
        Err(why) => return off(format!("Could not read the branch: {why}")),
        Ok(PrOutcome::Unavailable(why)) => return off(why.clone()),
        Ok(PrOutcome::Ready(state)) => state,
    };
    if state.github.is_none() {
        return off(format!(
            "{} is not a GitHub remote, so there is no pull request to open",
            state.remote
        ));
    }
    if state.on_base() {
        return off(format!(
            "On {}: switch to a feature branch to open a pull request",
            state.branch
        ));
    }
    let into = state.base.as_deref().unwrap_or("the default branch");
    let mut status = format!("{} → {into}", state.branch);
    match state.push {
        PushState::NoUpstream => status.push_str(" · not pushed yet"),
        PushState::Ahead(1) => status.push_str(" · 1 commit to push"),
        PushState::Ahead(n) => status.push_str(&format!(" · {n} commits to push")),
        PushState::Unknown => status.push_str(" · may need pushing"),
        PushState::UpToDate => {}
    }
    if state.uncommitted {
        status.push_str(" · uncommitted changes are not included");
    }
    PrWords {
        status,
        button: if state.needs_push() {
            "Push & Open PR"
        } else {
            "Open a PR"
        },
        enabled: true,
    }
}

/// What the "Merge into …" bar of a worktree tab names: the worktree's branch, and the branch it
/// merges back into (`None`: not recorded, so the main checkout's branch at merge time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOffer {
    pub branch: String,
    pub base: Option<String>,
}

impl MergeOffer {
    /// The line beside the button, and the button's label.
    pub fn words(&self) -> (String, String) {
        match &self.base {
            Some(base) => (
                format!("Worktree branch {} → {base}", self.branch),
                format!("Merge into {base}…"),
            ),
            None => (
                format!(
                    "Worktree branch {} → the main checkout's branch",
                    self.branch
                ),
                "Merge Back…".to_owned(),
            ),
        }
    }
}

/// A file the user asked to open in the external diff tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFile {
    /// Repository-relative, as git named it.
    pub path: String,
    /// The commit or tree the old side is read from.
    pub from: String,
    /// The new side when it is a checkpoint; `None`: the working file.
    pub to_checkpoint: Option<String>,
    pub worktree: Option<PathBuf>,
}

/// A file the user asked to open in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFile {
    /// Repository-relative, as the diff named it.
    pub path: String,
    /// The first changed line in the new file, when the row's diff names one.
    pub line: Option<u32>,
    pub worktree: Option<PathBuf>,
}

/// A file a commit from the panel would include.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFile {
    /// Repository-relative, as the diff named it.
    pub path: String,
    /// The path it was renamed from: committed with it, so the rename is whole.
    pub old_path: Option<String>,
}

impl CommitFile {
    /// Every path the commit must name for this file.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.old_path.as_deref())
    }
}

/// What "Commit…" hands the window: the repository whose diff is on show, the whole files and
/// partial-hunk patches chosen in it, and how many files were listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitAsk {
    pub repo: PathBuf,
    pub files: Vec<CommitFile>,
    pub patches: Vec<agent_kit::commit::HunkPatch>,
    pub listed: usize,
    pub worktree: Option<SectionCheckout>,
}

/// The other worktree a commit acts on: its title and the git directory it had when its section was drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionCheckout {
    pub title: String,
    pub git_dir: PathBuf,
}

/// Why the panel offers no commit right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOff {
    /// The diff compares checkpoints or a target branch, not the working tree: no bar.
    OtherBase,
    /// Nothing uncommitted is listed (clean, not a repository, or not read yet): no bar.
    NoChanges,
    /// A merge, rebase, cherry-pick or revert is half done.
    InProgress(InProgress),
    /// The push behind "Push & Open PR" is running.
    Pushing,
    /// Every file is unticked.
    NothingChosen,
}

impl CommitOff {
    /// Whether the bar is hidden altogether, rather than shown with its reason.
    pub fn hides_bar(self) -> bool {
        match self {
            CommitOff::OtherBase | CommitOff::NoChanges => true,
            CommitOff::InProgress(_) | CommitOff::Pushing | CommitOff::NothingChosen => false,
        }
    }

    /// The sentence beside the disabled button.
    pub fn reason(self) -> &'static str {
        match self {
            CommitOff::OtherBase => "Commits are made from the Uncommitted view",
            CommitOff::NoChanges => "Nothing to commit",
            CommitOff::InProgress(op) => op.reason(),
            CommitOff::Pushing => "Wait for the push to finish",
            CommitOff::NothingChosen => "Tick the files to commit",
        }
    }
}

/// Why no commit is offered, if one is not: the view on show, how many files it lists and how
/// many are ticked, the operation git has half done, and whether a push runs.
pub fn commit_off(
    uncommitted: bool,
    listed: usize,
    chosen: usize,
    op: Option<InProgress>,
    pushing: bool,
) -> Option<CommitOff> {
    if !uncommitted {
        Some(CommitOff::OtherBase)
    } else if listed == 0 {
        Some(CommitOff::NoChanges)
    } else if let Some(op) = op {
        Some(CommitOff::InProgress(op))
    } else if pushing {
        Some(CommitOff::Pushing)
    } else if chosen == 0 {
        Some(CommitOff::NothingChosen)
    } else {
        None
    }
}

/// Whether a listed file can be ticked for a commit. A name that is not valid UTF-8 reached the
/// panel decoded lossily, and would name some other file to git.
pub fn committable(stat: &crate::diff::FileStat) -> bool {
    agent_kit::commit::committable_path(&stat.path)
        && stat
            .old_path
            .as_deref()
            .is_none_or(agent_kit::commit::committable_path)
}

/// Why a row has no tick box that can be ticked.
pub const UNCOMMITTABLE: &str =
    "This file's name cannot be passed on exactly (it is not valid UTF-8): commit it in a terminal";

/// The tick box of a row that cannot be committed from here: unticked, off, and saying why.
fn uncommittable_tick() -> gtk4::CheckButton {
    let check = gtk4::CheckButton::builder()
        .valign(gtk4::Align::Center)
        .active(false)
        .sensitive(false)
        .tooltip_text(UNCOMMITTABLE)
        .build();
    check.update_property(&[gtk4::accessible::Property::Label(UNCOMMITTABLE)]);
    check
}

/// The words beside a usable Commit button.
/// The status page's words for a folder outside any repository.
pub const NOT_A_REPO: &str = "Changes are tracked only inside a git repository, and this \
folder is not in one. To track them, run git init in it.";

/// The status page's words while "This session" has no checkpoint yet.
pub const SESSION_NOT_STARTED: &str = "This session's changes are tracked from the moment \
its first turn starts.";

/// The panel's session line, e.g. `This session: 3 files changed, +12 −4`.
pub fn session_words(stat: crate::git::SessionStat) -> String {
    if stat.files == 0 {
        return "This session: no files changed".to_owned();
    }
    let noun = if stat.files == 1 { "file" } else { "files" };
    format!(
        "This session: {} {noun} changed, +{} −{}",
        stat.files, stat.added, stat.deleted
    )
}

/// How many of the session's other worktrees the total leaves out, `None` when none.
pub fn uncounted_words(uncounted: usize) -> Option<String> {
    match uncounted {
        0 => None,
        1 => Some("1 other worktree not counted".to_owned()),
        n => Some(format!("{n} other worktrees not counted")),
    }
}

pub fn chosen_words(chosen: usize, listed: usize) -> String {
    match (chosen, listed) {
        (1, 1) => "1 file to commit".to_owned(),
        (c, l) if c == l => format!("All {l} files to commit"),
        (c, l) => format!("{c} of {l} files to commit"),
    }
}

/// The words beside a usable Commit button when partial-hunk selections may be present.
pub fn chosen_words_with_hunks(chosen: usize, listed: usize, partial: bool) -> String {
    if !partial {
        return chosen_words(chosen, listed);
    }
    match (chosen, listed) {
        (1, 1) => "1 file (selected hunks) to commit".to_owned(),
        (c, l) => format!("{c} of {l} files (selected hunks) to commit"),
    }
}

type OpenHandler = Rc<dyn Fn(OpenFile)>;
type EditHandler = Rc<dyn Fn(EditFile)>;
type PrHandler = Rc<dyn Fn(PrState)>;
type CommitHandler = Rc<dyn Fn(CommitAsk)>;
type MergeHandler = Rc<dyn Fn()>;
type SectionMergeHandler = Rc<dyn Fn(SectionMergeAsk)>;
/// A row's tick box, held weakly (its row owns it), with the row's path.
type Tick = (glib::WeakRef<gtk4::CheckButton>, String);
/// A hunk's tick box (held weakly: its row's expander owns it), with its file path and identity key.
type HunkTick = (glib::WeakRef<gtk4::CheckButton>, String, HunkKey);
type HunkKey = String;
type PopHandler = Rc<dyn Fn()>;
/// A popped-out panel's parent window and its destroy handler.
type ParentWatch = (glib::WeakRef<gtk4::Window>, glib::SignalHandlerId);

/// Coordinate-free identity for a hunk so refresh keeps exclusions matched to the same hunk even
/// when earlier hunks are added or reverted and line numbers shift.
fn hunk_key(hunk: &agent_kit::diff::DiffHunk) -> HunkKey {
    let heading = hunk
        .header
        .splitn(3, "@@")
        .nth(2)
        .map(str::trim)
        .unwrap_or_default();
    format!("{heading}\n{}", hunk.body)
}

/// Per-file hunk split for uncommitted modified files with at least two hunks.
#[derive(Clone)]
struct HunkFile {
    chunk: String,
    hunks: Vec<agent_kit::diff::DiffHunk>,
}

/// The diff on show: its left side, and its right side when that is a checkpoint.
type Sides = (String, Option<String>);

/// The "Commit…" bar and the files it would commit. Cheap to clone: every field is a reference.
#[derive(Clone)]
struct CommitBar {
    bar: gtk4::Box,
    /// Ticks or unticks every file.
    all: gtk4::CheckButton,
    status: gtk4::Label,
    button: gtk4::Button,
    face: gtk4::Stack,
    spinner: gtk4::Spinner,
    data: CommitData,
}

/// The commit bar's state, shared by the panel and the bar's handlers. Cheap to clone: every
/// field is a reference.
#[derive(Clone)]
struct CommitData {
    /// A commit is running (`set_committing`).
    committing: Rc<Cell<bool>>,
    /// "Commit…" was pressed and its dialog is not up yet (`set_preparing`): a second press
    /// would open a second dialog.
    preparing: Rc<Cell<bool>>,
    /// The files the Uncommitted diff on show lists (empty for another base, or none).
    listed: Rc<RefCell<Vec<CommitFile>>>,
    /// Paths the user unticked. Kept across refreshes, so a file that appears starts ticked
    /// and one the user left out stays out.
    unticked: Rc<RefCell<BTreeSet<String>>>,
    /// Per-file hunk identities the user unticked (for files with 2+ hunks). Kept across refreshes.
    unticked_hunks: Rc<RefCell<HashMap<String, BTreeSet<HunkKey>>>>,
    /// Hunk splits for multi-hunk modified files in the current uncommitted diff.
    hunk_groups: Rc<RefCell<HashMap<String, HunkFile>>>,
    /// Each listed row's tick box (held weakly: its row owns it), with its path.
    ticks: Rc<RefCell<Vec<Tick>>>,
    /// Each expanded hunk's tick box (held weakly: its row owns it).
    hunk_ticks: Rc<RefCell<Vec<HunkTick>>>,
    /// The repository the diff on show was read from.
    repo: Rc<RefCell<Option<PathBuf>>>,
    /// The operation git has half done there, as the last refresh read it.
    op: Rc<Cell<Option<InProgress>>>,
    /// The diff on show is the Uncommitted one.
    uncommitted: Rc<Cell<bool>>,
    /// Set while code moves the tick boxes, so that is not taken for the user's choice.
    syncing: Rc<Cell<bool>>,
    handler: Rc<RefCell<Option<CommitHandler>>>,
    /// The message being written, kept while the dialog is closed; cleared by a commit. Never
    /// stored anywhere else: it goes with the tab.
    draft: Rc<RefCell<String>>,
    draft_request: Rc<RefCell<Option<(CommitAsk, i64)>>>,
}

impl CommitData {
    /// Splits ticked choices into whole-file commits and partial-hunk patches, in diff order.
    fn chosen_split(&self) -> (Vec<CommitFile>, Vec<agent_kit::commit::HunkPatch>) {
        let unticked = self.unticked.borrow();
        let unticked_hunks = self.unticked_hunks.borrow();
        let groups = self.hunk_groups.borrow();
        let mut whole = Vec::new();
        let mut patches = Vec::new();
        for file in self.listed.borrow().iter() {
            if unticked.contains(&file.path) {
                continue;
            }
            if let Some(group) = groups.get(&file.path) {
                let off = unticked_hunks.get(&file.path);
                let selected: Vec<usize> = group
                    .hunks
                    .iter()
                    .enumerate()
                    .filter(|(_, h)| off.is_none_or(|s| !s.contains(&hunk_key(h))))
                    .map(|(i, _)| i)
                    .collect();
                if selected.is_empty() {
                    continue;
                }
                if selected.len() == group.hunks.len() {
                    whole.push(file.clone());
                } else if let Some(patch) =
                    agent_kit::diff::build_hunk_patch(&group.chunk, &selected)
                {
                    patches.push(agent_kit::commit::HunkPatch {
                        path: file.path.clone(),
                        patch,
                        chosen: selected.len(),
                        total: group.hunks.len(),
                    });
                } else {
                    whole.push(file.clone());
                }
            } else {
                whole.push(file.clone());
            }
        }
        (whole, patches)
    }

    /// `(active, inconsistent)` state of `path`'s row checkbox.
    fn chosen_file_state(&self, path: &str) -> (bool, bool) {
        if self.unticked.borrow().contains(path) {
            return (false, false);
        }
        if let Some(group) = self.hunk_groups.borrow().get(path) {
            let total = group.hunks.len();
            let off = self.unticked_hunks.borrow().get(path).map_or(0, |s| {
                group
                    .hunks
                    .iter()
                    .filter(|h| s.contains(&hunk_key(h)))
                    .count()
            });
            if off == 0 {
                (true, false)
            } else if off >= total {
                (false, false)
            } else {
                (false, true)
            }
        } else {
            (true, false)
        }
    }

    /// Drops stale hunk choices after a refresh, promoting all-unticked to whole-file unticked.
    fn prune_hunk_choices(&self) {
        let groups = self.hunk_groups.borrow();
        let mut unticked_hunks = self.unticked_hunks.borrow_mut();
        let mut unticked = self.unticked.borrow_mut();
        unticked_hunks.retain(|path, set| {
            let Some(group) = groups.get(path) else {
                return false;
            };
            let current: BTreeSet<HunkKey> = group.hunks.iter().map(hunk_key).collect();
            set.retain(|k| current.contains(k));
            if set.is_empty() {
                return false;
            }
            if set.len() >= current.len() {
                unticked.insert(path.clone());
                return false;
            }
            true
        });
    }
}

impl std::ops::Deref for CommitBar {
    type Target = CommitData;
    fn deref(&self) -> &CommitData {
        &self.data
    }
}

/// A [`CommitBar`] for its own widgets' handlers: the widgets held weakly, so no handler keeps
/// the widget it is connected to alive.
#[derive(Clone)]
struct WeakCommitBar {
    bar: glib::WeakRef<gtk4::Box>,
    all: glib::WeakRef<gtk4::CheckButton>,
    status: glib::WeakRef<gtk4::Label>,
    button: glib::WeakRef<gtk4::Button>,
    face: glib::WeakRef<gtk4::Stack>,
    spinner: glib::WeakRef<gtk4::Spinner>,
    data: CommitData,
}

impl WeakCommitBar {
    fn upgrade(&self) -> Option<CommitBar> {
        Some(CommitBar {
            bar: self.bar.upgrade()?,
            all: self.all.upgrade()?,
            status: self.status.upgrade()?,
            button: self.button.upgrade()?,
            face: self.face.upgrade()?,
            spinner: self.spinner.upgrade()?,
            data: self.data.clone(),
        })
    }
}

impl CommitBar {
    fn new() -> Self {
        let all = gtk4::CheckButton::builder()
            .valign(gtk4::Align::Center)
            .tooltip_text("Tick or untick every file")
            .build();
        all.update_property(&[gtk4::accessible::Property::Label("Commit every file")]);
        let status = gtk4::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["dim-label", "caption"])
            .build();
        let content = adw::ButtonContent::builder()
            .icon_name("at-object-select-symbolic")
            .label("Commit…")
            .build();
        let busy = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk4::Align::Center)
            .build();
        let spinner = gtk4::Spinner::new();
        busy.append(&spinner);
        busy.append(&gtk4::Label::new(Some("Committing…")));
        let face = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .build();
        face.add_named(&content, Some("idle"));
        face.add_named(&busy, Some("busy"));
        let button = gtk4::Button::builder()
            .child(&face)
            .valign(gtk4::Align::Center)
            .tooltip_text("Commit the ticked files, after showing the command")
            .css_classes(["pill", "diff-commit"])
            .sensitive(false)
            .build();
        let bar = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        bar.append(&all);
        bar.append(&status);
        bar.append(&button);
        Self {
            bar,
            all,
            status,
            button,
            face,
            spinner,
            data: CommitData {
                committing: Rc::new(Cell::new(false)),
                preparing: Rc::new(Cell::new(false)),
                listed: Rc::new(RefCell::new(Vec::new())),
                unticked: Rc::new(RefCell::new(BTreeSet::new())),
                unticked_hunks: Rc::new(RefCell::new(HashMap::new())),
                hunk_groups: Rc::new(RefCell::new(HashMap::new())),
                ticks: Rc::new(RefCell::new(Vec::new())),
                hunk_ticks: Rc::new(RefCell::new(Vec::new())),
                repo: Rc::new(RefCell::new(None)),
                op: Rc::new(Cell::new(None)),
                uncommitted: Rc::new(Cell::new(false)),
                syncing: Rc::new(Cell::new(false)),
                handler: Rc::new(RefCell::new(None)),
                draft: Rc::new(RefCell::new(String::new())),
                draft_request: Rc::new(RefCell::new(None)),
            },
        }
    }

    /// The bar for the bar's own signal handlers: its widgets held weakly, so no handler keeps
    /// the widget it is connected to alive.
    fn downgrade(&self) -> WeakCommitBar {
        WeakCommitBar {
            bar: self.bar.downgrade(),
            all: self.all.downgrade(),
            status: self.status.downgrade(),
            button: self.button.downgrade(),
            face: self.face.downgrade(),
            spinner: self.spinner.downgrade(),
            data: self.data.clone(),
        }
    }

    /// Redraws the bar for the diff on show, the ticks and what is running.
    fn sync(&self, pushing: bool) {
        let listed = self.listed.borrow().len();
        let (whole, patches) = self.chosen_split();
        let chosen = whole.len() + patches.len();
        let partial = !patches.is_empty();
        let off = commit_off(
            self.uncommitted.get() && self.repo.borrow().is_some(),
            listed,
            chosen,
            self.op.get(),
            pushing,
        );
        let committing = self.committing.get();
        // A commit running keeps its bar, whatever a refresh meanwhile found ("git is busy").
        self.bar
            .set_visible(committing || !off.is_some_and(CommitOff::hides_bar));
        let words = match off {
            _ if committing => "Committing the chosen files…".to_owned(),
            Some(off) => off.reason().to_owned(),
            None => chosen_words_with_hunks(chosen, listed, partial),
        };
        self.status.set_text(&words);
        self.button
            .set_sensitive(off.is_none() && !committing && !self.preparing.get());
        self.syncing.set(true);
        self.all.set_visible(
            !committing && !off.is_some_and(|o| matches!(o, CommitOff::InProgress(_))),
        );
        let all_ticked = listed > 0 && chosen == listed && !partial;
        self.all.set_active(all_ticked);
        self.all.set_inconsistent(chosen > 0 && !all_ticked);
        self.syncing.set(false);
    }
}

/// Where the reader is in the file list: the files open, the one with the keyboard's focus and
/// how far down.
struct ReadingPlace {
    expanded: BTreeSet<String>,
    focused: Option<String>,
    /// The panel's file in focus ([`DiffPanel::focused_file`]).
    in_focus: Option<String>,
    scroll: f64,
}

/// The panel's widgets. Cheap to clone: every field is a reference.
#[derive(Clone)]
pub struct DiffPanel {
    /// The panel's place beside the thread. It stays there, and stays the panel's identity,
    /// while the panel is popped out (then it is hidden and empty).
    pub root: gtk4::Box,
    /// Everything the panel shows: in `root`, or in its own window when popped out.
    pub(in crate::window) content: gtk4::Box,
    /// Where `content` sits while docked: the Changes page of `pages`.
    changes_page: gtk4::Box,
    /// The Activity page: the thread's activity summary, put there by the window.
    activity_page: gtk4::Box,
    /// The Images page: the thread's images, put there by the window.
    images_page: gtk4::Box,
    /// Changes, Activity and Images, one shown at a time under the panel's switch.
    pages: gtk4::Stack,
    #[cfg_attr(not(test), allow(dead_code))]
    show_activity: gtk4::ToggleButton,
    show_images: gtk4::ToggleButton,
    /// The window the panel is popped out into, if it is.
    detached: Rc<RefCell<Option<adw::Window>>>,
    /// The parent window's destroy handler while popped out, to drop on docking.
    parent_watch: Rc<RefCell<Option<ParentWatch>>>,
    pop: gtk4::Button,
    pop_handler: Rc<RefCell<Option<PopHandler>>>,
    /// The "Open a PR" bar under the diff.
    pr_bar: gtk4::Box,
    pr_status: gtk4::Label,
    pr_button: gtk4::Button,
    pr_content: adw::ButtonContent,
    pr_face: gtk4::Stack,
    pr_spinner: gtk4::Spinner,
    /// A push for the pull request is running (`set_pushing`).
    pr_pushing: Rc<Cell<bool>>,
    pr_state: Rc<RefCell<Option<PrState>>>,
    pr_handler: Rc<RefCell<Option<PrHandler>>>,
    /// The "Commit…" bar under the diff, above the PR bar.
    commit: CommitBar,
    /// The comments on diff lines and the review bar under the diff, above the commit bar.
    review: review::Review,
    /// The "Merge into …" bar of a worktree tab, under the PR bar.
    merge_bar: gtk4::Box,
    merge_status: gtk4::Label,
    merge_button: gtk4::Button,
    merge_label: gtk4::Label,
    merge_face: gtk4::Stack,
    merge_spinner: gtk4::Spinner,
    /// A merge is running (`set_merging`).
    merging: Rc<Cell<bool>>,
    /// "Merge into …" was pressed and its dialog is not up yet (`set_merge_preparing`).
    merge_preparing: Rc<Cell<bool>>,
    merge_handler: Rc<RefCell<Option<MergeHandler>>>,
    base: gtk4::DropDown,
    /// The base the refresh in flight was started with.
    begun_base: Rc<Cell<DiffBase>>,
    summary: gtk4::Label,
    refresh: gtk4::Button,
    undo: gtk4::Button,
    /// What the Undo button restores to, for the diff on show.
    undo_to: Rc<RefCell<Option<String>>>,
    stack: gtk4::Stack,
    status: adw::StatusPage,
    retry: gtk4::Button,
    /// On the status page while "This session" has nothing to show: switches to Uncommitted.
    show_uncommitted: gtk4::Button,
    /// Under the header: what this session changed, whatever base is on show.
    session_total: gtk4::Label,
    /// The folder headers and file rows of the diff on show.
    files: gtk4::Box,
    /// The scroller around them.
    page: gtk4::ScrolledWindow,
    /// Each file row's path, to carry the reader's place over a refresh.
    rows: Rc<RefCell<Vec<(String, gtk4::Expander)>>>,
    /// The base of the diff those rows are of.
    shown_base: Rc<Cell<Option<DiffBase>>>,
    /// Under the files: why some diffs are not shown (too large, cut short).
    note: gtk4::Label,
    /// Each listed file's diff text, by `stats` index (empty: not shown).
    chunks: Rc<RefCell<Vec<String>>>,
    /// How many file rows are listed.
    file_rows: Rc<Cell<usize>>,
    /// Every file view built so far, recoloured with the theme.
    views: Rc<RefCell<Vec<gtk4::TextView>>>,
    /// The diff colours, for views built after a theme change.
    colours: Rc<RefCell<DiffColours>>,
    /// Bumped by every refresh, so a slow one that finishes after a newer one
    /// cannot overwrite it.
    generation: Rc<super::Generation>,
    /// Called with the file to open when a row's "Open in …" is clicked.
    open_handler: Rc<RefCell<Option<OpenHandler>>>,
    /// Called with the file to open when a row's "Open in ‹editor›" is clicked.
    edit_handler: Rc<RefCell<Option<EditHandler>>>,
    /// The diff on show, for the rows' open buttons.
    shown_sides: Rc<RefCell<Option<Sides>>>,
    /// The split view the panel sits in beside its page (`attach`), whose `show-sidebar` is
    /// whether it is on show there. Without one, the panel's own visibility is.
    split: Rc<RefCell<Option<glib::WeakRef<adw::OverlaySplitView>>>>,
    /// The file row the user last expanded or moved focus to: what a saved prompt's `{file}`
    /// falls back to. Kept across a refresh while the file is still listed.
    focused: Rc<RefCell<Option<String>>>,
    own_heading: gtk4::Label,
    own_status: gtk4::Label,
    own_actions: gtk4::Box,
    own_retry: gtk4::Button,
    own_uncommitted: gtk4::Button,
    own_message: Rc<RefCell<Option<String>>>,
    others: gtk4::Box,
    other_count: Rc<Cell<usize>>,
    others_noted: Rc<Cell<bool>>,
    others_open: Rc<RefCell<BTreeSet<PathBuf>>>,
    section_merge_handler: Rc<RefCell<Option<SectionMergeHandler>>>,
    sections_busy: Rc<RefCell<BTreeSet<PathBuf>>>,
    section_buttons: Rc<RefCell<Vec<SectionButton>>>,
    section_ids: Rc<RefCell<Vec<SectionId>>>,
}

/// Another worktree of the session, as one section of the panel.
#[derive(Debug, Clone)]
pub struct WorktreeSection {
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
    pub outcome: Result<DiffOutcome, String>,
    pub merge: Option<SectionMerge>,
    pub git_dir: Option<PathBuf>,
}

/// Where a section's branch merges back: its branch, the base the main checkout has out, and that checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionMerge {
    pub branch: String,
    pub base: String,
    pub main_toplevel: PathBuf,
}

/// What a section's "Merge into …" hands the window: the worktree, its title and where it merges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionMergeAsk {
    pub path: PathBuf,
    pub title: String,
    pub merge: SectionMerge,
}

/// A section on show: its worktree and the git directory it had when drawn.
type SectionId = (PathBuf, Option<PathBuf>);

/// A section's action button, held weakly, with its worktree and whether it is the commit one.
type SectionButton = (glib::WeakRef<gtk4::Button>, PathBuf, bool);

/// Turns the buttons of the section of `path` off while an action on it is under way, on once done.
fn mark_section(
    busy: &RefCell<BTreeSet<PathBuf>>,
    buttons: &RefCell<Vec<SectionButton>>,
    path: &std::path::Path,
    on: bool,
) {
    if on {
        busy.borrow_mut().insert(path.to_path_buf());
    } else {
        busy.borrow_mut().remove(path);
    }
    for (button, at, _) in buttons.borrow().iter() {
        if at == path {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(!on);
            }
        }
    }
}

/// What a section's "Commit…" commits: every committable file of its diff, whole. `None`: nothing to commit, or no checkout read.
pub fn section_commit_ask(section: &WorktreeSection, diff: &TabDiff) -> Option<CommitAsk> {
    let git_dir = section.git_dir.clone()?;
    let files: Vec<CommitFile> = diff
        .stats
        .iter()
        .filter(|stat| committable(stat))
        .map(|stat| CommitFile {
            path: stat.path.clone(),
            old_path: stat.old_path.clone(),
        })
        .collect();
    (!files.is_empty()).then(|| CommitAsk {
        repo: section.path.clone(),
        listed: diff.stats.len(),
        files,
        patches: Vec::new(),
        worktree: Some(SectionCheckout {
            title: section.title.clone(),
            git_dir,
        }),
    })
}

/// The line under a section's title: its changes, or why it shows none.
fn section_summary(outcome: &Result<DiffOutcome, String>) -> String {
    match outcome {
        Err(err) => format!("Git failed: {err}"),
        Ok(DiffOutcome::NotRepo) => "No longer a git repository".to_owned(),
        Ok(DiffOutcome::Unavailable(reason)) => reason.clone(),
        Ok(DiffOutcome::Ready(diff)) if diff.stats.is_empty() => "No changes".to_owned(),
        Ok(DiffOutcome::Ready(diff)) => crate::diff::summary(&diff.stats),
    }
}

pub const INCOMPLETE_WORDS: &str = "Some of this session's worktrees may not be listed";

/// The line saying how many other worktrees have nothing to show.
fn quiet_words(count: usize) -> String {
    match count {
        1 => "1 other worktree, no changes".to_owned(),
        n => format!("{n} other worktrees, no changes"),
    }
}

/// Whether a section was read and has nothing to show.
fn section_is_quiet(outcome: &Result<DiffOutcome, String>) -> bool {
    matches!(outcome, Ok(DiffOutcome::Ready(diff)) if diff.stats.is_empty())
}

impl DiffPanel {
    pub fn new(colours: &DiffColours) -> Self {
        let labels: Vec<&str> = DiffBase::ALL.iter().map(|b| b.label()).collect();
        let base = gtk4::DropDown::from_strings(&labels);
        base.set_tooltip_text(Some("Compare against"));

        let summary = gtk4::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["dim-label"])
            .build();
        let refresh = gtk4::Button::builder()
            .icon_name("at-view-refresh-symbolic")
            .tooltip_text("Refresh")
            .css_classes(["flat"])
            .build();
        refresh.update_property(&[gtk4::accessible::Property::Label("Refresh changes")]);
        let header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();
        // Offered only for a checkpoint base with something to undo; see
        // `show_diff`.
        let undo = gtk4::Button::builder()
            .icon_name("at-edit-undo-symbolic")
            .tooltip_text("Undo these changes…")
            .css_classes(["flat"])
            .visible(false)
            .build();
        undo.update_property(&[gtk4::accessible::Property::Label("Undo these changes")]);
        let pop = gtk4::Button::builder()
            .icon_name(crate::icons::POP_OUT_ICON)
            .css_classes(["flat"])
            .build();
        header.append(&base);
        header.append(&summary);
        header.append(&undo);
        header.append(&refresh);
        header.append(&pop);

        // Under the diff: where the branch would go, and the button that opens its pull request
        // on GitHub (pushing first, when it has to).
        let pr_status = gtk4::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["dim-label", "caption"])
            .build();
        let pr_content = adw::ButtonContent::builder()
            .icon_name(crate::icons::PULL_REQUEST_ICON)
            .label("Open a PR")
            .build();
        // The button's face: its label, or a spinner while its push runs (`set_pushing`).
        let pr_busy = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk4::Align::Center)
            .build();
        let pr_spinner = gtk4::Spinner::new();
        pr_busy.append(&pr_spinner);
        pr_busy.append(&gtk4::Label::new(Some("Pushing…")));
        let pr_face = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .build();
        pr_face.add_named(&pr_content, Some("idle"));
        pr_face.add_named(&pr_busy, Some("busy"));
        let pr_button = gtk4::Button::builder()
            .child(&pr_face)
            .valign(gtk4::Align::Center)
            .css_classes(["pill", "suggested-action", "diff-open-pr"])
            .sensitive(false)
            .build();
        let pr_bar = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        pr_bar.append(&pr_status);
        pr_bar.append(&pr_button);

        // A worktree tab's way back: merge its branch into the branch it started from, after a
        // preview. Text only, like every bar button that runs git.
        let merge_status = gtk4::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["dim-label", "caption"])
            .build();
        let merge_label = gtk4::Label::new(Some("Merge Back…"));
        let merge_busy = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk4::Align::Center)
            .build();
        let merge_spinner = gtk4::Spinner::new();
        merge_busy.append(&merge_spinner);
        merge_busy.append(&gtk4::Label::new(Some("Merging…")));
        let merge_face = gtk4::Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .build();
        merge_face.add_named(&merge_label, Some("idle"));
        merge_face.add_named(&merge_busy, Some("busy"));
        let merge_button = gtk4::Button::builder()
            .child(&merge_face)
            .valign(gtk4::Align::Center)
            .css_classes(["pill", "diff-merge"])
            .tooltip_text("Preview merging this worktree's branch back, then merge it")
            .build();
        merge_button.update_property(&[gtk4::accessible::Property::Label("Merge Back…")]);
        let merge_bar = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        merge_bar.append(&merge_status);
        merge_bar.append(&merge_button);

        let retry = gtk4::Button::builder()
            .label("Retry")
            .halign(gtk4::Align::Center)
            .css_classes(["pill"])
            .visible(false)
            .build();
        let show_uncommitted = gtk4::Button::builder()
            .label("Show Uncommitted")
            .halign(gtk4::Align::Center)
            .css_classes(["pill"])
            .visible(false)
            .build();
        let status_buttons = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .halign(gtk4::Align::Center)
            .build();
        status_buttons.append(&retry);
        status_buttons.append(&show_uncommitted);
        let status = adw::StatusPage::builder()
            .child(&status_buttons)
            .vexpand(true)
            .build();
        status.add_css_class("compact");

        let files = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .margin_start(6)
            .margin_end(6)
            .margin_top(4)
            .margin_bottom(6)
            .build();
        let note = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .margin_top(6)
            .css_classes(["dim-label"])
            .build();
        let own_heading = gtk4::Label::builder()
            .xalign(0.0)
            .margin_start(6)
            .margin_end(6)
            .margin_top(6)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .css_classes(["heading", "diff-own-heading"])
            .visible(false)
            .build();
        let own_status = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .margin_start(6)
            .margin_end(6)
            .margin_top(4)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let own_retry = gtk4::Button::builder()
            .label("Retry")
            .css_classes(["pill"])
            .visible(false)
            .build();
        let own_uncommitted = gtk4::Button::builder()
            .label("Show Uncommitted")
            .css_classes(["pill"])
            .visible(false)
            .build();
        let own_actions = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .margin_start(6)
            .margin_end(6)
            .margin_top(4)
            .visible(false)
            .build();
        own_actions.append(&own_retry);
        own_actions.append(&own_uncommitted);
        {
            let retry = retry.clone();
            own_retry.connect_clicked(move |_| retry.emit_clicked());
            let show_uncommitted = show_uncommitted.clone();
            own_uncommitted.connect_clicked(move |_| show_uncommitted.emit_clicked());
        }
        let others = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .margin_start(6)
            .margin_end(6)
            .margin_top(6)
            .margin_bottom(6)
            .css_classes(["diff-other-worktrees"])
            .visible(false)
            .build();
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        column.append(&own_heading);
        column.append(&own_status);
        column.append(&own_actions);
        column.append(&files);
        column.append(&note);
        column.append(&others);
        let diff_page = gtk4::ScrolledWindow::builder()
            .vexpand(true)
            .child(&column)
            .build();

        let stack = gtk4::Stack::new();
        stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        stack.set_transition_duration(crate::brand::CROSSFADE_MS);
        stack.add_named(&status, Some("status"));
        stack.add_named(&diff_page, Some("diff"));

        // A landmark, docked or popped out: F6 cycles to it, and a screen reader can jump to it.
        let content = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .hexpand(true)
            .accessible_role(gtk4::AccessibleRole::Region)
            .build();
        content.update_property(&[gtk4::accessible::Property::Label("Changes")]);
        content.append(&header);
        // Read whatever base is on show, so "did this session change anything" is always answered.
        let session_total = gtk4::Label::builder()
            .xalign(0.0)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(6)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["caption", "diff-session-total"])
            .visible(false)
            .build();
        content.append(&session_total);
        content.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        content.append(&stack);
        let review_bar = review::bar();
        let review_separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        review_bar
            .region
            .bind_property("visible", &review_separator, "visible")
            .sync_create()
            .build();
        content.append(&review_separator);
        content.append(&review_bar.region);
        let shared_colours = Rc::new(RefCell::new(colours.clone()));
        let review = review::Review::new(&review_bar, Rc::clone(&shared_colours));
        let (review_send, review_discard) = (review_bar.send.clone(), review_bar.discard);
        let commit = CommitBar::new();
        let commit_separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        commit
            .bar
            .bind_property("visible", &commit_separator, "visible")
            .sync_create()
            .build();
        content.append(&commit_separator);
        content.append(&commit.bar);
        let pr_separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        pr_bar
            .bind_property("visible", &pr_separator, "visible")
            .sync_create()
            .build();
        content.append(&pr_separator);
        content.append(&pr_bar);
        let merge_separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        merge_bar
            .bind_property("visible", &merge_separator, "visible")
            .sync_create()
            .build();
        content.append(&merge_separator);
        content.append(&merge_bar);
        // No width request: the split view beside the page sizes it.
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .build();
        // Changes, the thread's Activity and its Images share the panel; a thread opens on
        // Changes.
        let show_changes = gtk4::ToggleButton::builder()
            .label("Changes")
            .active(true)
            .hexpand(true)
            .build();
        let show_activity = gtk4::ToggleButton::builder()
            .label("Activity")
            .hexpand(true)
            .group(&show_changes)
            .tooltip_text("What the thread did: its turns, branches, files and tools")
            .build();
        let show_images = gtk4::ToggleButton::builder()
            .label("Images")
            .hexpand(true)
            .group(&show_changes)
            .tooltip_text(
                "Every image in the thread and its sub-agents: screenshots, images read and shown",
            )
            .build();
        let switch = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .css_classes(["linked", "diff-panel-switch"])
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .margin_bottom(2)
            .build();
        switch.update_property(&[gtk4::accessible::Property::Label("Panel")]);
        switch.append(&show_changes);
        switch.append(&show_activity);
        switch.append(&show_images);
        let changes_page = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        changes_page.append(&content);
        let activity_page = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        let images_page = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        let pages = gtk4::Stack::builder().vexpand(true).build();
        pages.add_named(&changes_page, Some("changes"));
        pages.add_named(&activity_page, Some("activity"));
        pages.add_named(&images_page, Some("images"));
        pages.set_visible_child_name("changes");
        // The three toggles are a group: the one turned on names the page.
        for (button, page) in [
            (&show_changes, "changes"),
            (&show_activity, "activity"),
            (&show_images, "images"),
        ] {
            let shown = pages.downgrade();
            button.connect_toggled(move |b| {
                if let Some(pages) = shown.upgrade().filter(|_| b.is_active()) {
                    pages.set_visible_child_name(page);
                }
            });
        }
        root.append(&switch);
        root.append(&pages);

        let panel = Self {
            root,
            content,
            changes_page,
            activity_page,
            images_page,
            pages,
            show_activity,
            show_images,
            detached: Rc::new(RefCell::new(None)),
            parent_watch: Rc::new(RefCell::new(None)),
            pop,
            pop_handler: Rc::new(RefCell::new(None)),
            pr_bar,
            pr_status,
            pr_button,
            pr_content,
            pr_face,
            pr_spinner,
            pr_pushing: Rc::new(Cell::new(false)),
            pr_state: Rc::new(RefCell::new(None)),
            pr_handler: Rc::new(RefCell::new(None)),
            commit,
            review,
            merge_bar,
            merge_status,
            merge_button,
            merge_label,
            merge_face,
            merge_spinner,
            merging: Rc::new(Cell::new(false)),
            merge_preparing: Rc::new(Cell::new(false)),
            merge_handler: Rc::new(RefCell::new(None)),
            base,
            begun_base: Rc::new(Cell::new(DiffBase::default())),
            summary,
            refresh,
            undo,
            undo_to: Rc::new(RefCell::new(None)),
            stack,
            status,
            retry,
            show_uncommitted,
            session_total,
            files,
            page: diff_page,
            rows: Rc::default(),
            shown_base: Rc::default(),
            note,
            chunks: Rc::new(RefCell::new(Vec::new())),
            file_rows: Rc::new(Cell::new(0)),
            views: Rc::new(RefCell::new(Vec::new())),
            colours: shared_colours,
            generation: Rc::new(super::Generation::new()),
            open_handler: Rc::new(RefCell::new(None)),
            edit_handler: Rc::new(RefCell::new(None)),
            shown_sides: Rc::new(RefCell::new(None)),
            split: Rc::new(RefCell::new(None)),
            focused: Rc::new(RefCell::new(None)),
            own_heading,
            own_status,
            own_actions,
            own_retry,
            own_uncommitted,
            own_message: Rc::new(RefCell::new(None)),
            others,
            other_count: Rc::new(Cell::new(0)),
            others_noted: Rc::new(Cell::new(false)),
            others_open: Rc::new(RefCell::new(BTreeSet::new())),
            section_merge_handler: Rc::new(RefCell::new(None)),
            sections_busy: Rc::new(RefCell::new(BTreeSet::new())),
            section_buttons: Rc::new(RefCell::new(Vec::new())),
            section_ids: Rc::new(RefCell::new(Vec::new())),
        };
        panel.set_colours(colours);
        panel.show_pop_state();
        // A change of base refreshes (`connect_refresh`).
        let base = panel.base.clone();
        panel.show_uncommitted.connect_clicked(move |_| {
            if let Some(pos) = DiffBase::ALL
                .iter()
                .position(|b| *b == DiffBase::Uncommitted)
            {
                base.set_selected(pos as u32);
            }
        });

        let review = panel.review.clone();
        review_send.connect_clicked(move |_| review.send_now());
        let review = panel.review.clone();
        let parent = panel.content.downgrade();
        review_discard.connect_clicked(move |_| {
            let n = review.drafts().len();
            if n < 2 {
                review.clear();
                return;
            }
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let dialog = adw::AlertDialog::new(
                Some(&format!("Discard {}?", review::count_words(n))),
                Some("The comments are deleted and not sent."),
            );
            dialog.add_responses(&[("cancel", "Cancel"), ("discard", "Discard")]);
            dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");
            let review = review.clone();
            dialog.connect_response(None, move |_, response| {
                if response == "discard" {
                    review.clear();
                }
            });
            dialog.present(Some(&parent));
        });

        let handler = Rc::clone(&panel.pr_handler);
        let state = Rc::clone(&panel.pr_state);
        panel.pr_button.connect_clicked(move |_| {
            let (Some(handler), Some(state)) = (handler.borrow().clone(), state.borrow().clone())
            else {
                return;
            };
            handler(state);
        });
        let weak = panel.commit.downgrade();
        let pushing = Rc::clone(&panel.pr_pushing);
        panel.commit.button.connect_clicked(move |_| {
            let Some(bar) = weak.upgrade() else {
                return;
            };
            let (Some(handler), Some(repo)) =
                (bar.handler.borrow().clone(), bar.repo.borrow().clone())
            else {
                return;
            };
            let (files, patches) = bar.chosen_split();
            if (files.is_empty() && patches.is_empty())
                || bar.committing.get()
                || bar.preparing.get()
            {
                return;
            }
            // Off until the window has its dialog up (or has said why not): `set_preparing`.
            bar.preparing.set(true);
            bar.sync(pushing.get());
            let listed = bar.listed.borrow().len();
            handler(CommitAsk {
                repo,
                files,
                patches,
                listed,
                worktree: None,
            });
        });
        let weak = panel.commit.downgrade();
        let pushing = Rc::clone(&panel.pr_pushing);
        panel.commit.all.connect_toggled(move |all| {
            let Some(bar) = weak.upgrade() else {
                return;
            };
            if bar.syncing.get() {
                return;
            }
            // A partly ticked box shows as unticked, so a click on it ticks everything; a click
            // on a fully ticked one unticks everything.
            let tick = all.is_active();
            {
                let mut unticked = bar.unticked.borrow_mut();
                let mut unticked_hunks = bar.unticked_hunks.borrow_mut();
                for file in bar.listed.borrow().iter() {
                    if tick {
                        unticked.remove(&file.path);
                    } else {
                        unticked.insert(file.path.clone());
                    }
                    unticked_hunks.remove(&file.path);
                }
            }
            bar.syncing.set(true);
            all.set_inconsistent(false);
            for (check, _) in bar.ticks.borrow().iter() {
                if let Some(check) = check.upgrade() {
                    check.set_inconsistent(false);
                    check.set_active(tick);
                }
            }
            for (check, _, _) in bar.hunk_ticks.borrow().iter() {
                if let Some(check) = check.upgrade() {
                    check.set_active(tick);
                }
            }
            bar.syncing.set(false);
            bar.sync(pushing.get());
        });
        let handler = Rc::clone(&panel.merge_handler);
        let (merging, preparing) = (Rc::clone(&panel.merging), Rc::clone(&panel.merge_preparing));
        panel.merge_button.connect_clicked(move |button| {
            let Some(handler) = handler.borrow().clone() else {
                return;
            };
            if merging.get() || preparing.get() {
                return;
            }
            // Off until the window has its dialog up (or has said why not).
            preparing.set(true);
            button.set_sensitive(false);
            handler();
        });
        let handler = Rc::clone(&panel.pop_handler);
        panel.pop.connect_clicked(move |_| {
            let handler = handler.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        });
        panel
    }

    /// The pop-out button's icon and words for where the panel is.
    fn show_pop_state(&self) {
        let (icon, words) = if self.is_detached() {
            (
                crate::icons::CHANGES_PANEL_ICON,
                "Put back beside the thread",
            )
        } else {
            (crate::icons::POP_OUT_ICON, "Open in its own window")
        };
        self.pop.set_icon_name(icon);
        self.pop.set_tooltip_text(Some(words));
        self.pop
            .update_property(&[gtk4::accessible::Property::Label(words)]);
    }

    /// The file in focus in the panel (the row last expanded or focused), while the panel is on
    /// show and lists it; its path as the panel shows it, from the repository's top.
    pub fn focused_file(&self) -> Option<String> {
        if !self.is_shown() {
            return None;
        }
        self.focused.borrow().clone()
    }

    /// Whether the panel is in its own window.
    pub fn is_detached(&self) -> bool {
        self.detached.borrow().is_some()
    }

    /// Whether the panel is on show: beside the thread, or in its own window.
    pub fn is_shown(&self) -> bool {
        self.is_beside() || self.is_detached()
    }

    /// Whether the panel is on show beside its page: docked, or laid over the page in a
    /// narrow window.
    pub fn is_beside(&self) -> bool {
        match self.split() {
            Some(split) => split.shows_sidebar() && !self.is_detached(),
            None => self.root.get_visible(),
        }
    }

    /// Puts the thread's activity summary on the panel's Activity page (once).
    pub fn set_activity(&self, widget: &impl IsA<gtk4::Widget>) {
        if self.activity_page.first_child().is_none() {
            self.activity_page.append(widget);
        }
    }

    /// Shows the Activity page (`true`) or Changes, as the panel's switch does (tests).
    #[cfg(test)]
    pub fn show_activity(&self, activity: bool) {
        self.show_activity.set_active(activity);
        if !activity {
            self.pages.set_visible_child_name("changes");
        }
    }

    /// Whether the Activity page is the one shown (tests).
    #[cfg(test)]
    pub fn activity_shown(&self) -> bool {
        self.pages.visible_child_name().as_deref() == Some("activity")
    }

    /// Puts the thread's images on the panel's Images page (once).
    pub fn set_images(&self, widget: &impl IsA<gtk4::Widget>) {
        if self.images_page.first_child().is_none() {
            self.images_page.append(widget);
        }
    }

    /// Shows the Images page, as the panel's switch does.
    pub fn show_images(&self) {
        self.show_images.set_active(true);
    }

    /// What F6 reaches in the panel: the page on show (Changes, the Activity summary or the
    /// Images).
    pub fn region_root(&self) -> gtk4::Widget {
        match self.pages.visible_child_name().as_deref() {
            Some("activity") => self.activity_page.clone().upcast(),
            Some("images") => self.images_page.clone().upcast(),
            _ => self.content.clone().upcast(),
        }
    }

    /// Puts the panel in `split`, the page's split view, as its end sidebar: from then on that
    /// view's `show-sidebar` is whether the panel is shown beside the page.
    pub fn attach(&self, split: &adw::OverlaySplitView) {
        split.set_sidebar(Some(&self.root));
        *self.split.borrow_mut() = Some(split.downgrade());
        // A split view that stops laying its sidebar over the page shows it again by itself;
        // while the panel is in its own window that would be an empty place: keep it hidden.
        let detached = Rc::clone(&self.detached);
        split.connect_show_sidebar_notify(move |split| {
            if split.shows_sidebar() && detached.borrow().is_some() {
                let split = split.downgrade();
                let detached = Rc::clone(&detached);
                glib::idle_add_local_once(move || {
                    if let Some(split) = split.upgrade().filter(|_| detached.borrow().is_some()) {
                        split.set_show_sidebar(false);
                    }
                });
            }
        });
    }

    /// The split view the panel sits in, while it lives.
    pub fn split(&self) -> Option<adw::OverlaySplitView> {
        self.split
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
    }

    /// Calls `pop` when the pop-out button is clicked (out, or back in when popped out).
    pub fn connect_pop(&self, pop: impl Fn() + 'static) {
        *self.pop_handler.borrow_mut() = Some(Rc::new(pop));
    }

    /// Moves the panel into a window of its own, titled after `title`, or brings that window to
    /// the front if it is already out. Closing the window (or [`Self::dock`]) puts the panel
    /// back; `parent` closing closes it too.
    pub fn pop_out(&self, parent: &gtk4::Window, title: &str) {
        if let Some(window) = self.detached.borrow().as_ref() {
            window.present();
            return;
        }
        self.changes_page.remove(&self.content);
        let header = adw::HeaderBar::new();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&self.content));
        let window = adw::Window::builder()
            .title(format!("Changes — {title}"))
            .default_width(parent.width().clamp(MIN_WIDTH * 2, 640))
            .default_height((parent.height() * 4 / 5).clamp(480, 900))
            .content(&toolbar)
            .build();
        window.add_css_class("diff-window");
        // A dialog over the popped-out panel closes on a press outside it, as Escape does.
        crate::dialogs::close_dialogs_on_outside_click(&window);
        *self.detached.borrow_mut() = Some(window.clone());
        self.set_shown(false);

        let panel = self.clone();
        window.connect_close_request(move |_| {
            // The window is closing itself: take the panel back and let it go.
            panel.take_back();
            glib::Propagation::Proceed
        });
        let panel = self.clone();
        // The thread's window closing takes the panel's window with it.
        let watch = parent.connect_destroy(move |_| panel.dock());
        *self.parent_watch.borrow_mut() = Some((parent.downgrade(), watch));
        self.show_pop_state();
        window.present();
    }

    /// Puts a popped-out panel back beside the thread, shown, and closes its window.
    pub fn dock(&self) {
        if let Some(window) = self.take_back() {
            window.destroy();
        }
    }

    /// Moves the content back beside the thread and returns the (now empty) window it was in.
    fn take_back(&self) -> Option<adw::Window> {
        let window = self.detached.borrow_mut().take()?;
        if let Some((parent, watch)) = self.parent_watch.borrow_mut().take() {
            if let Some(parent) = parent.upgrade() {
                parent.disconnect(watch);
            }
        }
        if let Some(toolbar) = window.content().and_downcast::<adw::ToolbarView>() {
            toolbar.set_content(None::<&gtk4::Widget>);
        }
        self.changes_page.append(&self.content);
        self.show_pop_state();
        self.set_shown(true);
        Some(window)
    }

    /// Brings a popped-out panel's window to the front.
    pub fn present(&self) {
        if let Some(window) = self.detached.borrow().as_ref() {
            window.present();
        }
    }

    /// The widget dialogs about this panel are shown over: in whichever window it is in.
    pub fn dialog_parent(&self) -> gtk4::Widget {
        self.content.clone().upcast()
    }

    /// Calls `open` with the branch's state when "Open a PR" is clicked.
    pub fn connect_open_pr(&self, open: impl Fn(PrState) + 'static) {
        *self.pr_handler.borrow_mut() = Some(Rc::new(open));
    }

    /// Shows the branch's pull-request state from a refresh, unless a newer refresh has started.
    /// `None`: not a repository, and no bar at all.
    pub fn show_pr(&self, generation: u64, outcome: Option<Result<PrOutcome, String>>) {
        if !self.generation.is_current(generation) {
            return;
        }
        let Some(outcome) = outcome else {
            self.pr_bar.set_visible(false);
            *self.pr_state.borrow_mut() = None;
            return;
        };
        let words = pr_words(&outcome);
        self.pr_status.set_text(&words.status);
        self.pr_status.set_tooltip_text(Some(&words.status));
        self.pr_content.set_label(words.button);
        // A refresh landing mid-push (or mid-commit) keeps the button busy: only the end of
        // what runs frees it.
        self.pr_button.set_sensitive(
            words.enabled && !self.pr_pushing.get() && !self.commit.committing.get(),
        );
        self.pr_button.set_tooltip_text(Some(if words.enabled {
            "Open this branch's pull request page on GitHub in the browser"
        } else {
            &words.status
        }));
        *self.pr_state.borrow_mut() = match outcome {
            Ok(PrOutcome::Ready(state)) if words.enabled => Some(state),
            _ => None,
        };
        self.pr_bar.set_visible(true);
    }

    /// While the push behind "Push & Open PR" runs, the button spins and says so, and cannot be
    /// pressed again, whatever refreshes land meanwhile. Its end gives the button back as the
    /// last refresh left it (pressable only with a branch ready to open).
    pub fn set_pushing(&self, pushing: bool) {
        self.pr_pushing.set(pushing);
        self.pr_face
            .set_visible_child_name(if pushing { "busy" } else { "idle" });
        if pushing {
            self.pr_spinner.start();
            self.pr_button.set_sensitive(false);
        } else {
            self.pr_spinner.stop();
            self.pr_button
                .set_sensitive(self.pr_state.borrow().is_some() && !self.commit.committing.get());
        }
        self.commit.sync(pushing);
    }

    /// Binds the panel's comments to its tab's thread: until then none can be made. True the
    /// first time, when the caller loads the thread's saved drafts ([`Self::restore_review`]).
    pub fn bind_review(&self, thread: &str) -> bool {
        self.review.bind(thread)
    }

    /// Takes `thread`'s saved drafts, read from the store.
    pub fn restore_review(&self, thread: &str, drafts: Vec<agent_kit::store::ReviewDraft>) {
        self.review.restore(thread, drafts);
    }

    /// The saved drafts could not be read: nothing is written over them.
    pub fn review_load_failed(&self, thread: &str) {
        self.review.load_failed(thread);
    }

    /// Calls `persist` with the thread and its whole draft list (redacted) after every change.
    pub fn connect_review_persist(
        &self,
        persist: impl Fn(String, Vec<agent_kit::store::ReviewDraft>) + 'static,
    ) {
        self.review.set_persist(Rc::new(persist));
    }

    /// Calls `send` with the composed review when "Send Review" is clicked; `Err` is shown.
    pub fn connect_send_review(&self, send: impl Fn(String) -> Result<(), String> + 'static) {
        self.review.set_send(Rc::new(send));
    }

    /// Calls `merge` when "Merge into …" is clicked.
    pub fn connect_merge(&self, merge: impl Fn() + 'static) {
        *self.merge_handler.borrow_mut() = Some(Rc::new(merge));
    }

    /// Shows, from a refresh, the "Merge into …" bar of a worktree tab (`None`: no bar), unless a
    /// newer refresh has started.
    pub fn show_merge(&self, generation: u64, offer: Option<MergeOffer>) {
        if !self.generation.is_current(generation) {
            return;
        }
        let Some(offer) = offer else {
            self.merge_bar.set_visible(false);
            return;
        };
        let (status, button) = offer.words();
        self.merge_status.set_text(&status);
        self.merge_status.set_tooltip_text(Some(&status));
        self.merge_label.set_text(&button);
        self.merge_button
            .update_property(&[gtk4::accessible::Property::Label(&button)]);
        self.sync_merge();
        self.merge_bar.set_visible(true);
    }

    fn sync_merge(&self) {
        self.merge_button
            .set_sensitive(!self.merging.get() && !self.merge_preparing.get());
    }

    /// While a merge runs, its button spins and says so, and cannot be pressed again.
    pub fn set_merging(&self, merging: bool) {
        self.merging.set(merging);
        self.merge_face
            .set_visible_child_name(if merging { "busy" } else { "idle" });
        if merging {
            self.merge_spinner.start();
        } else {
            self.merge_spinner.stop();
        }
        self.sync_merge();
    }

    /// Ends (or starts) the wait between a "Merge into …" press and its dialog being up.
    pub fn set_merge_preparing(&self, preparing: bool) {
        self.merge_preparing.set(preparing);
        self.sync_merge();
    }

    /// The merge bar's status, button label, whether it can be pressed and whether a merge is
    /// running, when it is shown (tests).
    #[cfg(test)]
    pub fn merge_view(&self) -> Option<(String, String, bool, bool)> {
        self.merge_bar.is_visible().then(|| {
            (
                self.merge_status.text().to_string(),
                self.merge_label.text().to_string(),
                self.merge_button.is_sensitive(),
                self.merge_face.visible_child_name().as_deref() == Some("busy"),
            )
        })
    }

    /// Presses "Merge into …" (tests).
    #[cfg(test)]
    pub fn press_merge(&self) {
        self.merge_button.emit_clicked();
    }

    /// Calls `check` with the new-side comments when "Send Review" is clicked, before the review
    /// is composed: it must look for each in its working file off the main thread and call `done`
    /// on it with one answer per comment, in order. The button spins until then.
    pub fn connect_review_check(
        &self,
        check: impl Fn(Vec<agent_kit::review_check::CheckAsk>, review::CheckDone) + 'static,
    ) {
        self.review.set_check(Rc::new(check));
    }

    /// Adds a comment made on one of the thread's file-change cards to the review (`path` from
    /// the repository's top). `None` while no thread is bound; else how many comments there are.
    pub fn add_card_comment(
        &self,
        path: &str,
        span: &crate::diff::CommentSpan,
        note: &str,
    ) -> Option<usize> {
        self.review.add_from_card(path, span, note)
    }

    /// The repository the diff on show came from, once a refresh has found one.
    pub fn shown_repo(&self) -> Option<PathBuf> {
        self.commit.repo.borrow().clone()
    }

    /// Calls `commit` with the chosen files when "Commit…" is clicked.
    pub fn connect_commit(&self, commit: impl Fn(CommitAsk) + 'static) {
        *self.commit.handler.borrow_mut() = Some(Rc::new(commit));
    }

    /// Shows, from a refresh, the repository its diff came from (`None`: none) and the operation
    /// git has half done there, unless a newer refresh has started.
    pub fn show_commit(&self, generation: u64, repo: Option<PathBuf>, op: Option<InProgress>) {
        if !self.generation.is_current(generation) {
            return;
        }
        *self.commit.repo.borrow_mut() = repo;
        self.commit.op.set(op);
        self.commit.sync(self.pr_pushing.get());
    }

    /// While a commit runs, its button spins and says so, and neither it nor the PR button can
    /// be pressed, whatever refreshes land meanwhile.
    pub fn set_committing(&self, committing: bool) {
        self.commit.committing.set(committing);
        self.commit
            .face
            .set_visible_child_name(if committing { "busy" } else { "idle" });
        if committing {
            self.commit.spinner.start();
            self.pr_button.set_sensitive(false);
        } else {
            self.commit.spinner.stop();
            self.pr_button
                .set_sensitive(self.pr_state.borrow().is_some() && !self.pr_pushing.get());
        }
        self.commit.sync(self.pr_pushing.get());
    }

    /// Ends (or starts) the wait between a "Commit…" press and its dialog being up: the button
    /// is off meanwhile, so one press opens one dialog.
    pub fn set_preparing(&self, preparing: bool) {
        self.commit.preparing.set(preparing);
        self.commit.sync(self.pr_pushing.get());
    }

    /// The commit message being written in this tab, kept while its dialog is closed.
    pub fn commit_draft(&self) -> String {
        self.commit.draft.borrow().clone()
    }

    /// Keeps (or, with an empty text, clears) the commit message being written.
    pub fn set_commit_draft(&self, text: &str) {
        *self.commit.draft.borrow_mut() = text.to_owned();
    }

    pub(super) fn set_draft_request(&self, ask: CommitAsk, seq: i64) {
        *self.commit.draft_request.borrow_mut() = Some((ask, seq));
    }

    pub(super) fn clear_draft_request(&self) {
        *self.commit.draft_request.borrow_mut() = None;
    }

    pub(super) fn draft_request(&self, ask: &CommitAsk) -> Option<i64> {
        let (files, patches) = self.commit.chosen_split();
        let saved = self.commit.draft_request.borrow();
        let (original, seq) = saved.as_ref()?;
        (original.repo == ask.repo
            && original.files == ask.files
            && original.patches == ask.patches
            && files == ask.files
            && patches == ask.patches
            && self.commit.repo.borrow().as_ref() == Some(&ask.repo))
        .then_some(*seq)
    }

    /// The commit bar's words, whether it can be pressed and whether a commit is running, when
    /// it is shown (tests).
    #[cfg(test)]
    pub fn commit_view(&self) -> Option<(String, bool, bool)> {
        self.commit.bar.is_visible().then(|| {
            (
                self.commit.status.text().to_string(),
                self.commit.button.is_sensitive(),
                self.commit.face.visible_child_name().as_deref() == Some("busy"),
            )
        })
    }

    /// Whether the PR button shows a push in flight (tests).
    #[cfg(test)]
    pub fn is_pushing(&self) -> bool {
        self.pr_face.visible_child_name().as_deref() == Some("busy")
    }

    /// The PR bar's status, button label and whether it can be pressed (tests).
    #[cfg(test)]
    pub fn pr_view(&self) -> Option<(String, String, bool)> {
        self.pr_bar.is_visible().then(|| {
            (
                self.pr_status.text().to_string(),
                self.pr_content.label().to_string(),
                self.pr_button.is_sensitive(),
            )
        })
    }

    /// Shows or hides the panel beside its page (its split view's sidebar, once attached).
    pub fn set_shown(&self, shown: bool) {
        match self.split() {
            Some(split) => split.set_show_sidebar(shown),
            None => self.root.set_visible(shown),
        }
    }

    /// The base currently chosen in the dropdown.
    pub fn base(&self) -> DiffBase {
        DiffBase::ALL
            .get(self.base.selected() as usize)
            .copied()
            .unwrap_or_default()
    }

    /// Selects [`DiffBase::Uncommitted`] in the dropdown.
    /// Shows `base`, e.g. "This session" for a new thread's panel.
    pub fn select_base(&self, base: DiffBase) {
        if let Some(pos) = DiffBase::ALL.iter().position(|b| *b == base) {
            self.base.set_selected(pos as u32);
        }
    }

    /// Shows what this session changed, saying how many other worktrees it leaves out (`None`: not known, the line is hidden).
    pub fn set_session_stat(&self, stat: Option<crate::git::SessionStat>, uncounted: usize) {
        match stat {
            Some(stat) => {
                let words = match uncounted_words(uncounted) {
                    Some(left) => format!("{} · {left}", session_words(stat)),
                    None => session_words(stat),
                };
                self.session_total.set_text(&words);
                self.session_total.set_visible(true);
            }
            None => self.session_total.set_visible(false),
        }
    }

    pub fn select_uncommitted(&self) {
        self.select_base(DiffBase::Uncommitted);
    }

    /// Calls `refresh` when the user asks for one: the refresh button, the
    /// retry button, or a change of base.
    pub fn connect_refresh(&self, refresh: impl Fn() + Clone + 'static) {
        let on_click = refresh.clone();
        self.refresh.connect_clicked(move |_| on_click());
        let on_retry = refresh.clone();
        self.retry.connect_clicked(move |_| on_retry());
        self.base.connect_selected_notify(move |_| refresh());
    }

    /// Recolours the diff text, as when the terminal theme changes: every file
    /// view built so far, and those built from now on.
    pub fn set_colours(&self, colours: &DiffColours) {
        apply_view_colours(colours);
        *self.colours.borrow_mut() = colours.clone();
        for view in self.views.borrow().iter() {
            colour_tags(view, colours);
            self.review.recolour(view);
        }
    }

    /// What the panel shows: the stack page, the status title, the summary,
    /// the diff text (every file's, expanded or not, then the note) and how
    /// many files are listed.
    #[cfg(test)]
    pub fn visible_state(&self) -> (String, String, String, String, usize) {
        let mut text = self.chunks.borrow().concat();
        if self.note.is_visible() {
            text.push('\n');
            text.push_str(&self.note.text());
        }
        (
            self.stack
                .visible_child_name()
                .map(|s| s.to_string())
                .unwrap_or_default(),
            self.status.title().to_string(),
            self.summary.text().to_string(),
            text,
            self.file_rows.get(),
        )
    }

    /// The folder headers on show, in order (tests).
    #[cfg(test)]
    pub fn folder_headers(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut child = self.files.first_child();
        while let Some(widget) = child {
            if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                out.push(label.text().to_string());
            }
            child = widget.next_sibling();
        }
        out
    }

    /// The file rows' expanders, in order (tests).
    #[cfg(test)]
    pub fn file_expanders(&self) -> Vec<gtk4::Expander> {
        let mut out = Vec::new();
        let mut child = self.files.first_child();
        while let Some(widget) = child {
            if let Ok(expander) = widget.clone().downcast::<gtk4::Expander>() {
                out.push(expander);
            }
            child = widget.next_sibling();
        }
        out
    }

    /// Marks a refresh as started and returns its generation, which
    /// [`Self::show`] must be given back.
    pub fn begin(&self) -> u64 {
        let generation = self.generation.next();
        self.begun_base.set(self.base());
        self.summary.set_text("Loading…");
        generation
    }

    /// Shows a finished refresh, unless a newer one has started since.
    pub fn show(&self, generation: u64, result: Result<DiffOutcome, String>) {
        if !self.generation.is_current(generation) {
            return;
        }
        // Only the working tree's own diff can be committed from; the rows say so with a tick.
        self.commit
            .uncommitted
            .set(self.begun_base.get() == DiffBase::Uncommitted);
        self.commit.listed.borrow_mut().clear();
        self.commit.hunk_groups.borrow_mut().clear();
        self.commit.ticks.borrow_mut().clear();
        self.commit.hunk_ticks.borrow_mut().clear();
        match result {
            Err(err) => self.show_status("at-dialog-warning-symbolic", "Git failed", &err, true),
            Ok(DiffOutcome::NotRepo) => self.show_status(
                "at-folder-symbolic",
                "Not a git repository",
                NOT_A_REPO,
                false,
            ),
            Ok(DiffOutcome::Unavailable(reason)) => {
                let session = self.begun_base.get() == DiffBase::ThisTab;
                let reason = if session {
                    SESSION_NOT_STARTED.to_owned()
                } else {
                    reason
                };
                self.show_status(
                    "at-document-open-recent-symbolic",
                    "Nothing to show yet",
                    &reason,
                    false,
                );
                self.show_uncommitted.set_visible(session);
                self.sync_sections();
            }
            Ok(DiffOutcome::Ready(diff)) if diff.stats.is_empty() => {
                self.show_status("at-object-select-symbolic", "No changes", "", false)
            }
            Ok(DiffOutcome::Ready(diff)) => self.show_diff(&diff),
        }
        self.commit.sync(self.pr_pushing.get());
    }

    fn show_status(&self, icon: &str, title: &str, description: &str, retry: bool) {
        self.focused.borrow_mut().take();
        // No diff on show: every comment is kept, flagged as not in it.
        self.review.show(self.begun_base.get(), HashMap::new());
        self.set_undo(None);
        self.summary.set_text("");
        crate::icons::set_status_icon(&self.status, icon);
        self.status.set_title(title);
        // The description is markup; git's messages are not.
        self.status
            .set_description(Some(&glib::markup_escape_text(description)));
        self.retry.set_visible(retry);
        self.show_uncommitted.set_visible(false);
        self.stack.set_visible_child_name("status");
        *self.own_message.borrow_mut() = Some(if description.is_empty() {
            title.to_owned()
        } else {
            format!("{title}: {description}")
        });
        self.sync_sections();
    }

    /// Lays out the own folder beside the other worktrees, its status inline once there are others.
    fn sync_sections(&self) {
        let others = self.other_count.get() > 0;
        let noted = self.others_noted.get();
        self.own_heading.set_visible(others);
        self.others.set_visible(others || noted);
        let message = self.own_message.borrow().clone();
        match message {
            Some(message) if others || noted => {
                while let Some(child) = self.files.first_child() {
                    self.files.remove(&child);
                }
                self.rows.borrow_mut().clear();
                self.file_rows.set(0);
                self.note.set_visible(false);
                self.own_status.set_text(&message);
                self.own_status.set_visible(true);
                let retry = self.retry.is_visible();
                let uncommitted = self.show_uncommitted.is_visible();
                self.own_retry.set_visible(retry);
                self.own_uncommitted.set_visible(uncommitted);
                self.own_actions.set_visible(retry || uncommitted);
                self.stack.set_visible_child_name("diff");
            }
            Some(_) => {
                self.own_status.set_visible(false);
                self.own_actions.set_visible(false);
                self.stack.set_visible_child_name("status");
            }
            None => {
                self.own_status.set_visible(false);
                self.own_actions.set_visible(false);
            }
        }
    }

    /// Names the thread's own folder over its files, once other worktrees are listed too.
    pub fn set_own_title(&self, title: &str) {
        self.own_heading.set_text(title);
        self.own_heading.set_tooltip_text(Some(title));
    }

    /// Shows the session's other worktrees that changed, with `incomplete` as a caption beneath them, unless a newer refresh has started since.
    pub fn show_others(
        &self,
        generation: u64,
        sections: Vec<WorktreeSection>,
        incomplete: Option<&str>,
    ) {
        if !self.generation.is_current(generation) {
            return;
        }
        while let Some(child) = self.others.first_child() {
            self.others.remove(&child);
        }
        self.section_buttons.borrow_mut().clear();
        let total = sections.len();
        let shown: Vec<WorktreeSection> = sections
            .into_iter()
            .filter(|s| !section_is_quiet(&s.outcome) || s.merge.is_some())
            .collect();
        *self.section_ids.borrow_mut() = shown
            .iter()
            .map(|s| (s.path.clone(), s.git_dir.clone()))
            .collect();
        for section in &shown {
            self.others.append(&self.section_widget(section));
        }
        let quiet = total - shown.len();
        if quiet > 0 && !shown.is_empty() {
            self.others.append(
                &gtk4::Label::builder()
                    .label(quiet_words(quiet))
                    .xalign(0.0)
                    .margin_top(6)
                    .css_classes(["dim-label", "caption"])
                    .build(),
            );
        }
        if let Some(words) = incomplete {
            self.others.append(
                &gtk4::Label::builder()
                    .label(words)
                    .xalign(0.0)
                    .wrap(true)
                    .margin_top(6)
                    .css_classes(["dim-label", "caption"])
                    .build(),
            );
        }
        self.other_count.set(shown.len());
        self.others_noted.set(incomplete.is_some());
        self.sync_sections();
    }

    /// The captions under the other worktrees' sections.
    #[cfg(test)]
    fn other_captions(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut child = self.others.first_child();
        while let Some(widget) = child {
            if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                out.push(label.label().to_string());
            }
            child = widget.next_sibling();
        }
        out
    }

    /// How many other worktrees are listed.
    #[cfg(test)]
    pub fn other_sections(&self) -> usize {
        self.other_count.get()
    }

    /// One worktree's collapsible section, its files read-only beneath.
    fn section_widget(&self, section: &WorktreeSection) -> gtk4::Expander {
        let title = gtk4::Label::builder()
            .label(&section.title)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .css_classes(["heading"])
            .build();
        let summary = section_summary(&section.outcome);
        let detail = gtk4::Label::builder()
            .label(format!("{} · {summary}", section.detail))
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .build();
        let heading = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .hexpand(true)
            .tooltip_text(section.path.display().to_string())
            .build();
        heading.append(&title);
        heading.append(&detail);
        let open = self.others_open.borrow().contains(&section.path);
        let expander = gtk4::Expander::builder()
            .label_widget(&heading)
            .expanded(open)
            .margin_top(6)
            .build();
        expander.add_css_class("diff-worktree-section");
        expander.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{}, {}, {summary}",
            section.title, section.detail
        ))]);
        let child: gtk4::Widget = match &section.outcome {
            Ok(DiffOutcome::Ready(diff)) => self.section_body(section, diff).upcast(),
            _ => gtk4::Label::builder()
                .label(&summary)
                .xalign(0.0)
                .wrap(true)
                .margin_start(8)
                .css_classes(["dim-label"])
                .build()
                .upcast(),
        };
        child.set_margin_start(8);
        expander.set_child(Some(&child));
        let opened = Rc::clone(&self.others_open);
        let path = section.path.clone();
        expander.connect_expanded_notify(move |e| {
            if e.is_expanded() {
                opened.borrow_mut().insert(path.clone());
            } else {
                opened.borrow_mut().remove(&path);
            }
        });
        expander
    }

    /// A section's files, each with its diff-tool and editor buttons, under its Commit and Merge actions where they apply.
    fn section_body(&self, section: &WorktreeSection, diff: &TabDiff) -> gtk4::Box {
        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let actions = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .css_classes(["diff-section-actions"])
            .build();
        let commit = (self.begun_base.get() == DiffBase::Uncommitted)
            .then(|| section_commit_ask(section, diff))
            .flatten();
        if let Some(ask) = commit {
            let button = self.section_button(&section.path, true, "Commit…");
            button.set_tooltip_text(Some(&format!("Commit in {}", section.path.display())));
            let handler = Rc::clone(&self.commit.handler);
            let busy = Rc::clone(&self.sections_busy);
            let buttons = Rc::clone(&self.section_buttons);
            button.connect_clicked(move |_| {
                let Some(handler) = handler.borrow().clone() else {
                    return;
                };
                if busy.borrow().contains(&ask.repo) {
                    return;
                }
                mark_section(&busy, &buttons, &ask.repo, true);
                handler(ask.clone());
            });
            actions.append(&button);
        }
        if let Some(merge) = &section.merge {
            let button =
                self.section_button(&section.path, false, &format!("Merge into {}…", merge.base));
            button.set_tooltip_text(Some(&format!(
                "Merge {} into {} in {}",
                merge.branch,
                merge.base,
                merge.main_toplevel.display()
            )));
            let handler = Rc::clone(&self.section_merge_handler);
            let busy = Rc::clone(&self.sections_busy);
            let buttons = Rc::clone(&self.section_buttons);
            let ask = SectionMergeAsk {
                path: section.path.clone(),
                title: section.title.clone(),
                merge: merge.clone(),
            };
            button.connect_clicked(move |_| {
                let Some(handler) = handler.borrow().clone() else {
                    return;
                };
                if busy.borrow().contains(&ask.path) {
                    return;
                }
                mark_section(&busy, &buttons, &ask.path, true);
                handler(ask.clone());
            });
            actions.append(&button);
        }
        if actions.first_child().is_some() {
            body.append(&actions);
        }
        let sides = Rc::new(RefCell::new(Some((
            diff.from.clone(),
            diff.to_checkpoint.clone(),
        ))));
        let worktree = section.path.clone();
        body.append(&files_list(diff, &|stat, text| {
            vec![
                self.open_button(stat.path.clone(), Rc::clone(&sides), Some(worktree.clone()))
                    .upcast(),
                self.editor_button(
                    stat.path.clone(),
                    crate::diff::first_hunk_line(text),
                    Some(worktree.clone()),
                )
                .upcast(),
            ]
        }));
        body
    }

    /// One of a section's action buttons, off while an action on its worktree is under way.
    fn section_button(&self, path: &std::path::Path, commit: bool, label: &str) -> gtk4::Button {
        let button = gtk4::Button::builder()
            .label(label)
            .css_classes(["pill", "small"])
            .sensitive(!self.sections_busy.borrow().contains(path))
            .build();
        self.section_buttons
            .borrow_mut()
            .push((button.downgrade(), path.to_path_buf(), commit));
        button
    }

    /// Marks an action on the section of `path` as under way (its buttons off) or done.
    pub fn set_section_busy(&self, path: &std::path::Path, busy: bool) {
        mark_section(&self.sections_busy, &self.section_buttons, path, busy);
    }

    /// Whether an action on the section of `path` is under way (tests).
    #[cfg(test)]
    pub fn sections_busy_for_test(&self, path: &std::path::Path) -> bool {
        self.sections_busy.borrow().contains(path)
    }

    /// Whether a section of the worktree at `path`, with the git directory `git_dir`, is on show.
    pub fn shows_section(&self, path: &std::path::Path, git_dir: &std::path::Path) -> bool {
        self.section_ids
            .borrow()
            .iter()
            .any(|(at, dir)| at == path && dir.as_deref() == Some(git_dir))
    }

    /// Calls `merge` when a section's "Merge into …" is clicked.
    pub fn connect_section_merge(&self, merge: impl Fn(SectionMergeAsk) + 'static) {
        *self.section_merge_handler.borrow_mut() = Some(Rc::new(merge));
    }

    /// The section of `path`'s Commit and Merge buttons, when offered (tests).
    #[cfg(test)]
    pub fn section_actions(&self, path: &str) -> (Option<gtk4::Button>, Option<gtk4::Button>) {
        let mut found = (None, None);
        for (button, at, commit) in self.section_buttons.borrow().iter() {
            let Some(button) = button.upgrade() else {
                continue;
            };
            if at.as_path() != std::path::Path::new(path) {
                continue;
            }
            if *commit {
                found.0 = Some(button);
            } else {
                found.1 = Some(button);
            }
        }
        found
    }

    /// Calls `open` when a file row's "Open in …" is clicked.
    pub fn connect_open(&self, open: impl Fn(OpenFile) + 'static) {
        *self.open_handler.borrow_mut() = Some(Rc::new(open));
    }

    /// Calls `open` when a file row's "Open in ‹editor›" is clicked.
    pub fn connect_open_in_editor(&self, open: impl Fn(EditFile) + 'static) {
        *self.edit_handler.borrow_mut() = Some(Rc::new(open));
    }

    /// A row's "Open in ‹editor›" button. Always on offer: with no editor configured it opens
    /// the system's handler, and the tooltip says that cannot jump to a line. It opens at the
    /// row's first changed line (`line`).
    fn editor_button(
        &self,
        path: String,
        line: Option<u32>,
        worktree: Option<PathBuf>,
    ) -> gtk4::Button {
        let button = gtk4::Button::builder()
            .icon_name("at-document-edit-symbolic")
            .css_classes(["flat", "diff-open"])
            .valign(gtk4::Align::Center)
            .build();
        button.update_property(&[gtk4::accessible::Property::Label(
            "Open the file in the editor",
        )]);
        let refresh = |button: &gtk4::Button| match EditorTools::shared().get() {
            Some(tool) => button.set_tooltip_text(Some(&format!(
                "{}. Ctrl+click a line of the diff to open the file at it",
                crate::editor_tool::open_label(&tool)
            ))),
            None => button.set_tooltip_text(Some(crate::editor_tool::NO_EDITOR_HINT)),
        };
        refresh(&button);
        let conn = EditorTools::shared().connect_changed(glib::clone!(
            #[weak]
            button,
            move || refresh(&button)
        ));
        button.connect_destroy(move |_| EditorTools::shared().disconnect(conn));

        let handler = Rc::clone(&self.edit_handler);
        button.connect_clicked(move |_| {
            if let Some(handler) = handler.borrow().clone() {
                handler(EditFile {
                    path: path.clone(),
                    line,
                    worktree: worktree.clone(),
                });
            }
        });
        button
    }

    /// A row's "Open in ‹tool›" button: hidden while no tool is configured, and following the
    /// setting when it changes. Renamed files open as the new path (the old side reads empty).
    fn open_button(
        &self,
        path: String,
        sides: Rc<RefCell<Option<Sides>>>,
        worktree: Option<PathBuf>,
    ) -> gtk4::Button {
        let button = gtk4::Button::builder()
            .icon_name(crate::icons::EXTERNAL_ICON)
            .css_classes(["flat", "diff-open"])
            .valign(gtk4::Align::Center)
            .build();
        let refresh = |button: &gtk4::Button| match DiffTools::shared().get() {
            Some(tool) => {
                button.set_visible(true);
                let label = crate::diff_tool::open_label(&tool);
                button.set_tooltip_text(Some(&label));
                button.update_property(&[gtk4::accessible::Property::Label(&label)]);
            }
            None => {
                button.set_visible(false);
                button.set_tooltip_text(Some(crate::diff_tool::NO_TOOL_HINT));
                button.update_property(&[gtk4::accessible::Property::Label(
                    crate::diff_tool::NO_TOOL_HINT,
                )]);
            }
        };
        refresh(&button);
        let conn = DiffTools::shared().connect_changed(glib::clone!(
            #[weak]
            button,
            move || refresh(&button)
        ));
        button.connect_destroy(move |_| DiffTools::shared().disconnect(conn));

        let handler = Rc::clone(&self.open_handler);
        button.connect_clicked(move |_| {
            let (Some(handler), Some((from, to_checkpoint))) =
                (handler.borrow().clone(), sides.borrow().clone())
            else {
                return;
            };
            handler(OpenFile {
                path: path.clone(),
                from,
                to_checkpoint,
                worktree: worktree.clone(),
            });
        });
        button
    }

    /// A row's "include in the commit" tick box: ticked unless the user unticked this path.
    fn commit_tick(&self, path: &str) -> gtk4::CheckButton {
        let (active, inconsistent) = self.commit.chosen_file_state(path);
        let check = gtk4::CheckButton::builder()
            .valign(gtk4::Align::Center)
            .active(active)
            .inconsistent(inconsistent)
            .tooltip_text("Include in the commit")
            .build();
        check.add_css_class("diff-commit-tick");
        check.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Include {path} in the commit"
        ))]);
        let weak = self.commit.downgrade();
        let pushing = Rc::clone(&self.pr_pushing);
        let owned = path.to_owned();
        check.connect_toggled(move |check| {
            let Some(bar) = weak.upgrade() else {
                return;
            };
            if bar.syncing.get() {
                return;
            }
            let tick = check.is_active();
            if tick {
                bar.unticked.borrow_mut().remove(&owned);
            } else {
                bar.unticked.borrow_mut().insert(owned.clone());
            }
            bar.unticked_hunks.borrow_mut().remove(&owned);
            bar.syncing.set(true);
            check.set_inconsistent(false);
            for (hcheck, p, _) in bar.hunk_ticks.borrow().iter() {
                if p == &owned {
                    if let Some(hcheck) = hcheck.upgrade() {
                        hcheck.set_active(tick);
                    }
                }
            }
            bar.syncing.set(false);
            bar.sync(pushing.get());
        });
        self.commit
            .ticks
            .borrow_mut()
            .push((check.downgrade(), path.to_owned()));
        check
    }

    /// One hunk's "include in the commit" tick box inside an expanded multi-hunk file row.
    fn hunk_tick(
        commit: &CommitData,
        weak: WeakCommitBar,
        pushing: &Rc<Cell<bool>>,
        path: &str,
        hunk: &agent_kit::diff::DiffHunk,
    ) -> gtk4::CheckButton {
        let key = hunk_key(hunk);
        let unticked_file = commit.unticked.borrow().contains(path);
        let unticked_hunk = commit
            .unticked_hunks
            .borrow()
            .get(path)
            .is_some_and(|s| s.contains(&key));
        let label_text = format!("Hunk {}: {}", hunk.index + 1, hunk.header.trim());
        let label = gtk4::Label::builder()
            .label(&label_text)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["monospace", "caption"])
            .build();
        let check = gtk4::CheckButton::builder()
            .valign(gtk4::Align::Center)
            .active(!unticked_file && !unticked_hunk)
            .child(&label)
            .tooltip_text(format!("Include hunk {} of {path}", hunk.index + 1))
            .build();
        check.add_css_class("diff-hunk-tick");
        check.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Include hunk {} of {path} in the commit",
            hunk.index + 1
        ))]);
        let pushing = Rc::clone(pushing);
        let owned = path.to_owned();
        let key_cb = key.clone();
        check.connect_toggled(move |check| {
            let Some(bar) = weak.upgrade() else {
                return;
            };
            if bar.syncing.get() {
                return;
            }
            let tick = check.is_active();
            let keys: Vec<HunkKey> = bar
                .hunk_groups
                .borrow()
                .get(&owned)
                .map(|g| g.hunks.iter().map(hunk_key).collect())
                .unwrap_or_default();
            if tick {
                let was_unticked = bar.unticked.borrow_mut().remove(&owned);
                let mut map = bar.unticked_hunks.borrow_mut();
                if was_unticked && keys.len() > 1 {
                    let rest: BTreeSet<HunkKey> =
                        keys.into_iter().filter(|k| k != &key_cb).collect();
                    if !rest.is_empty() {
                        map.insert(owned.clone(), rest);
                    }
                } else if let Some(set) = map.get_mut(&owned) {
                    set.remove(&key_cb);
                    if set.is_empty() {
                        map.remove(&owned);
                    }
                }
            } else {
                let mut map = bar.unticked_hunks.borrow_mut();
                let set = map.entry(owned.clone()).or_default();
                set.insert(key_cb.clone());
                if !keys.is_empty() && keys.iter().all(|k| set.contains(k)) {
                    map.remove(&owned);
                    bar.unticked.borrow_mut().insert(owned.clone());
                }
            }
            let (active, inconsistent) = bar.chosen_file_state(&owned);
            bar.syncing.set(true);
            for (fcheck, p) in bar.ticks.borrow().iter() {
                if p == &owned {
                    if let Some(fcheck) = fcheck.upgrade() {
                        fcheck.set_inconsistent(inconsistent);
                        fcheck.set_active(active);
                    }
                }
            }
            bar.syncing.set(false);
            bar.sync(pushing.get());
        });
        commit
            .hunk_ticks
            .borrow_mut()
            .push((check.downgrade(), path.to_owned(), key));
        check
    }

    fn set_undo(&self, to: Option<String>) {
        self.undo.set_visible(to.is_some());
        *self.undo_to.borrow_mut() = to;
    }

    /// Calls `undo` with the revision to restore to when Undo is clicked.
    pub fn connect_undo(&self, undo: impl Fn(String) + 'static) {
        let undo_to = Rc::clone(&self.undo_to);
        self.undo.connect_clicked(move |_| {
            let target = undo_to.borrow().clone();
            if let Some(target) = target {
                undo(target);
            }
        });
    }

    /// Whether Undo is on offer.
    #[cfg(test)]
    pub fn undo_offered(&self) -> bool {
        self.undo.is_visible() && self.undo_to.borrow().is_some()
    }

    fn show_diff(&self, diff: &TabDiff) {
        self.set_undo(diff.undo_to.clone());
        self.summary.set_text(&crate::diff::summary(&diff.stats));
        // A refresh of the same diff leaves the reader where they were; another one (a new base,
        // turn or commit) is a new list, read from its top.
        let base = self.begun_base.get();
        let sides = Some((diff.from.clone(), diff.to_checkpoint.clone()));
        let same = self.shown_base.replace(Some(base)) == Some(base)
            && *self.shown_sides.borrow() == sides;
        *self.shown_sides.borrow_mut() = sides;
        let place = same.then(|| self.reading_place());
        while let Some(child) = self.files.first_child() {
            self.files.remove(&child);
        }
        self.rows.borrow_mut().clear();
        self.views.borrow_mut().clear();
        // A file no longer listed is no longer in focus.
        {
            let mut focused = self.focused.borrow_mut();
            if focused
                .as_ref()
                .is_some_and(|f| !diff.stats.iter().any(|s| &s.path == f))
            {
                *focused = None;
            }
        }

        let texts = file_texts(
            diff,
            "Not shown: the diff is too large. Open it in your diff tool.",
        );
        let by_stat: Vec<String> = texts.iter().map(|(text, _)| text.clone()).collect();
        // Before the rows are built: their Comment buttons register with the review.
        self.review.show(
            self.begun_base.get(),
            diff.stats
                .iter()
                .zip(&by_stat)
                .filter(|(_, chunk)| !chunk.is_empty())
                .map(|(stat, chunk)| (stat.path.clone(), Rc::from(chunk.as_str())))
                .collect(),
        );

        let mut rows = 0;
        for (folder, files) in crate::diff::group_by_folder(&diff.stats) {
            self.files.append(&folder_header(&folder, rows == 0));
            for index in files {
                let stat = &diff.stats[index];
                let (text, why_hidden) = texts[index].clone();
                if self.commit.uncommitted.get() && committable(stat) {
                    self.commit.listed.borrow_mut().push(CommitFile {
                        path: stat.path.clone(),
                        old_path: stat.old_path.clone(),
                    });
                    if why_hidden.is_none() && stat.old_path.is_none() {
                        if let Some((header, hunks)) = agent_kit::diff::split_hunks(&text) {
                            if !header.contains("\nnew file mode ")
                                && !header.contains("\ndeleted file mode ")
                            {
                                if hunks.len() >= 2 {
                                    self.commit.hunk_groups.borrow_mut().insert(
                                        stat.path.clone(),
                                        HunkFile {
                                            chunk: text.clone(),
                                            hunks,
                                        },
                                    );
                                } else if let [only] = hunks.as_slice() {
                                    // Two hunks shrunk to one: if that remaining hunk had been
                                    // excluded, keep it excluded as a whole-file untick.
                                    let excluded = self
                                        .commit
                                        .unticked_hunks
                                        .borrow()
                                        .get(&stat.path)
                                        .is_some_and(|s| s.contains(&hunk_key(only)));
                                    if excluded {
                                        self.commit.unticked.borrow_mut().insert(stat.path.clone());
                                    }
                                }
                            }
                        }
                    }
                }
                let row = self.file_row(stat, text, why_hidden);
                self.files.append(&row);
                self.rows.borrow_mut().push((stat.path.clone(), row));
                rows += 1;
            }
        }
        self.commit.prune_hunk_choices();
        self.file_rows.set(rows);
        *self.chunks.borrow_mut() = by_stat;

        let note = diff_note(diff);
        self.note.set_visible(note.is_some());
        self.note.set_text(note.as_deref().unwrap_or_default());
        self.stack.set_visible_child_name("diff");
        self.own_message.borrow_mut().take();
        self.sync_sections();
        match place {
            Some(place) => self.return_to(place),
            None => self.page.vadjustment().set_value(0.0),
        }
    }

    /// What of the file list a refresh must give back.
    fn reading_place(&self) -> ReadingPlace {
        let rows = self.rows.borrow();
        let focus = self.files.root().and_then(|root| root.focus());
        let focused = focus.and_then(|focus| {
            rows.iter().find(|(_, row)| {
                focus == *row.upcast_ref::<gtk4::Widget>() || focus.is_ancestor(row)
            })
        });
        ReadingPlace {
            expanded: rows
                .iter()
                .filter(|(_, row)| row.is_expanded())
                .map(|(path, _)| path.clone())
                .collect(),
            focused: focused.map(|(path, _)| path.clone()),
            in_focus: self.focused.borrow().clone(),
            scroll: self.page.vadjustment().value(),
        }
    }

    fn return_to(&self, place: ReadingPlace) {
        let rows = self.rows.borrow();
        for (path, row) in rows.iter() {
            if place.expanded.contains(path) {
                row.set_expanded(true);
            }
        }
        if let Some((_, row)) = rows
            .iter()
            .find(|(path, _)| Some(path) == place.focused.as_ref())
        {
            row.grab_focus();
        }
        // Opening the rows again named each in turn as the file in focus: it is the one it was.
        *self.focused.borrow_mut() = place
            .in_focus
            .filter(|file| rows.iter().any(|(path, _)| path == file));
        // Again once the new rows are laid out: until then the scroller has their old size, and
        // bringing the focused row into view can move it.
        let adjustment = self.page.vadjustment();
        adjustment.set_value(place.scroll);
        glib::idle_add_local_once(move || adjustment.set_value(place.scroll));
    }

    /// One changed file: a collapsed row (name, `+3 −1`, "Open in …") that expands to its own
    /// diff, built on first expand. `why_hidden`: shown instead of a diff there is no text for.
    fn file_row(
        &self,
        stat: &crate::diff::FileStat,
        text: String,
        why_hidden: Option<&'static str>,
    ) -> gtk4::Expander {
        let label = gtk4::Label::builder()
            .label(crate::diff::file_label(stat))
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .tooltip_text(stat.path.as_str())
            .build();
        let title = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        if self.commit.uncommitted.get() {
            if committable(stat) {
                title.append(&self.commit_tick(&stat.path));
            } else {
                title.append(&uncommittable_tick());
            }
        }
        title.append(&label);
        // Binary files open fine in a tool that knows them; the button is for every row.
        title.append(&self.open_button(stat.path.clone(), Rc::clone(&self.shown_sides), None));
        title.append(&self.editor_button(
            stat.path.clone(),
            crate::diff::first_hunk_line(&text),
            None,
        ));
        title.append(&self.review.comment_button(&stat.path, why_hidden));
        let expander = gtk4::Expander::builder()
            .label_widget(&title)
            .margin_start(8)
            .build();
        expander.add_css_class("diff-file");
        // Expanding a row, or moving focus to it, makes its file the one in focus.
        let focus = gtk4::EventControllerFocus::new();
        let (focused, path) = (Rc::clone(&self.focused), stat.path.clone());
        focus.connect_enter(move |_| *focused.borrow_mut() = Some(path.clone()));
        expander.add_controller(focus);
        let (focused, path) = (Rc::clone(&self.focused), stat.path.clone());
        expander.connect_expanded_notify(move |expander| {
            if expander.is_expanded() {
                *focused.borrow_mut() = Some(path.clone());
            }
        });

        let views = Rc::clone(&self.views);
        let colours = Rc::clone(&self.colours);
        let (edit, path) = (Rc::clone(&self.edit_handler), stat.path.clone());
        let review = self.review.clone();
        let hunks = self.commit.hunk_groups.borrow().get(&stat.path).cloned();
        let commit_weak = self.commit.downgrade();
        let pushing = Rc::clone(&self.pr_pushing);
        expander.connect_expanded_notify(move |expander| {
            if !expander.is_expanded() || expander.child().is_some() {
                return;
            }
            let child: gtk4::Widget = match why_hidden {
                Some(why) => gtk4::Label::builder()
                    .label(why)
                    .xalign(0.0)
                    .wrap(true)
                    .margin_start(6)
                    .css_classes(["dim-label"])
                    .build()
                    .upcast(),
                None => {
                    let view = file_view(&text, &colours.borrow());
                    open_at_ctrl_click(&view, &text, &path, &edit);
                    views.borrow_mut().push(view.clone());
                    let decorated = review.decorate(&path, &text, &view);
                    if let Some(group) = &hunks {
                        if let Some(bar) = commit_weak.upgrade() {
                            let container = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
                            let list = gtk4::Box::builder()
                                .orientation(gtk4::Orientation::Vertical)
                                .spacing(2)
                                .margin_start(6)
                                .css_classes(["diff-hunks"])
                                .build();
                            for hunk in &group.hunks {
                                list.append(&Self::hunk_tick(
                                    &bar,
                                    commit_weak.clone(),
                                    &pushing,
                                    &path,
                                    hunk,
                                ));
                            }
                            container.append(&list);
                            container.append(&decorated);
                            container.upcast()
                        } else {
                            decorated
                        }
                    } else {
                        decorated
                    }
                }
            };
            expander.set_child(Some(&child));
        });
        expander
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agent_kit::github::GithubRepo;

    #[test]
    fn the_session_line_says_what_the_session_changed() {
        let stat = |files, added, deleted| crate::git::SessionStat {
            files,
            added,
            deleted,
        };
        assert_eq!(
            session_words(stat(0, 0, 0)),
            "This session: no files changed"
        );
        assert_eq!(
            session_words(stat(1, 2, 0)),
            "This session: 1 file changed, +2 −0"
        );
        assert_eq!(
            session_words(stat(5, 120, 30)),
            "This session: 5 files changed, +120 −30"
        );
    }

    fn state(push: PushState) -> PrState {
        PrState {
            branch: "feat/x".into(),
            remote: "origin".into(),
            remote_branch: "feat/x".into(),
            base: Some("master".into()),
            github: Some(GithubRepo {
                host: "github.com".into(),
                owner: "o".into(),
                name: "r".into(),
            }),
            push,
            uncommitted: false,
        }
    }

    fn words(state: PrState) -> PrWords {
        pr_words(&Ok(PrOutcome::Ready(state)))
    }

    /// A shown panel over twenty one-line files, taller than its window.
    fn many_files() -> (glib::MainContext, DiffPanel, adw::Window) {
        let ctx = crate::testutil::native_init();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let window = adw::Window::builder()
            .default_width(500)
            .default_height(260)
            .content(&panel.root)
            .build();
        panel.set_shown(true);
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || panel
            .root
            .is_mapped()));
        (ctx, panel, window)
    }

    /// Refreshes as the window does, through a clone of the panel.
    fn refresh(panel: &DiffPanel, from: &str, added: &str) {
        let panel = panel.clone();
        let mut numstat = String::new();
        let mut text = String::new();
        for i in 0..20 {
            let path = format!("f{i:02}.rs");
            numstat.push_str(&format!("1\t0\t{path}\0"));
            text.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n\
                 @@ -1,1 +1,2 @@\n keep\n+{added}\n"
            ));
        }
        let diff = TabDiff {
            stats: crate::diff::parse_numstat(numstat.as_bytes()),
            text,
            omitted_lines: 0,
            too_large: false,
            undo_to: None,
            from: from.into(),
            to_checkpoint: None,
        };
        panel.show(panel.begin(), Ok(DiffOutcome::Ready(diff)));
    }

    fn open_rows(panel: &DiffPanel) -> Vec<usize> {
        let rows = panel.file_expanders();
        (0..rows.len()).filter(|&i| rows[i].is_expanded()).collect()
    }

    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_refresh_keeps_the_open_files_the_focus_and_the_scroll() {
        let (ctx, panel, window) = many_files();
        refresh(&panel, "HEAD", "one");
        let rows = panel.file_expanders();
        rows[2].set_expanded(true);
        rows[12].set_expanded(true);
        crate::testutil::settle(&ctx);
        assert!(rows[12].grab_focus());
        crate::testutil::settle(&ctx);
        let adjustment = panel.page.vadjustment();
        adjustment.set_value(150.0);
        crate::testutil::settle(&ctx);
        let scrolled = adjustment.value();
        assert!(scrolled > 0.0, "the list is taller than the window");

        refresh(&panel, "HEAD", "two");
        crate::testutil::settle(&ctx);
        assert_eq!(open_rows(&panel), [2, 12]);
        let focus = gtk4::prelude::GtkWindowExt::focus(&window);
        assert_eq!(
            focus.as_ref(),
            Some(panel.file_expanders()[12].upcast_ref())
        );
        assert_eq!(adjustment.value(), scrolled);
        window.destroy();
    }

    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_refresh_keeps_the_file_in_focus() {
        let (ctx, panel, window) = many_files();
        refresh(&panel, "HEAD", "one");
        // Opened last, though listed first.
        panel.file_expanders()[5].set_expanded(true);
        panel.file_expanders()[2].set_expanded(true);
        crate::testutil::settle(&ctx);
        assert_eq!(panel.focused_file().as_deref(), Some("f02.rs"));

        refresh(&panel, "HEAD", "two");
        crate::testutil::settle(&ctx);
        assert_eq!(open_rows(&panel), [2, 5]);
        assert_eq!(panel.focused_file().as_deref(), Some("f02.rs"));
        window.destroy();
    }

    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_another_diff_is_read_from_its_top() {
        let (ctx, panel, window) = many_files();
        refresh(&panel, "HEAD", "one");
        let adjustment = panel.page.vadjustment();
        let read_on = |panel: &DiffPanel| {
            panel.file_expanders()[2].set_expanded(true);
            crate::testutil::settle(&ctx);
            adjustment.set_value(150.0);
            crate::testutil::settle(&ctx);
            assert!(adjustment.value() > 0.0);
        };
        read_on(&panel);
        // Other sides, as a new turn or commit gives.
        refresh(&panel, "abc123", "two");
        crate::testutil::settle(&ctx);
        assert_eq!(open_rows(&panel), [0usize; 0]);
        assert_eq!(adjustment.value(), 0.0);

        // Another base, with sides that happen to be the same.
        read_on(&panel);
        panel.base.set_selected(1);
        refresh(&panel, "abc123", "two");
        crate::testutil::settle(&ctx);
        assert_eq!(open_rows(&panel), [0usize; 0]);
        assert_eq!(adjustment.value(), 0.0);
        window.destroy();
    }

    #[test]
    fn a_ctrl_click_opens_the_rows_new_line_and_never_guesses() {
        // Two hunks, a deletion between: rows are the panel's text lines.
        let text = "diff --git a/s.rs b/s.rs\n--- a/s.rs\n+++ b/s.rs\n\
                    @@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -10,2 +10,1 @@\n x\n-y\n";
        let line = |row| ctrl_click_edit(text, "s.rs", row).and_then(|f| f.line);
        assert_eq!(line(4), Some(1), "context");
        assert_eq!(line(5), Some(2), "a removed row: the line that replaced it");
        assert_eq!(line(6), Some(2), "added");
        assert_eq!(line(7), Some(3));
        assert_eq!(line(8), Some(10), "a hunk header: its first line");
        assert_eq!(line(10), Some(10), "a trailing removal: the line before it");
        for row in [0, 1, 2, 11, 500] {
            assert_eq!(ctrl_click_edit(text, "s.rs", row), None, "row {row}");
        }
        // A deleted file has no line to open.
        assert_eq!(
            ctrl_click_edit("@@ -1,2 +0,0 @@\n-a\n-b\n", "d.rs", 1),
            None
        );
        // A diff cut short keeps the lines it shows.
        assert_eq!(
            ctrl_click_edit("@@ -5,9 +5,9 @@\n a\n+b\n", "c.rs", 2),
            Some(EditFile {
                path: "c.rs".into(),
                line: Some(6),
                worktree: None,
            })
        );
    }

    #[test]
    fn the_pr_bar_says_where_the_branch_goes_and_what_it_needs() {
        let ready = words(state(PushState::UpToDate));
        assert_eq!(ready.status, "feat/x → master");
        assert_eq!(ready.button, "Open a PR");
        assert!(ready.enabled);

        let unpushed = words(state(PushState::NoUpstream));
        assert_eq!(unpushed.status, "feat/x → master · not pushed yet");
        assert_eq!(unpushed.button, "Push & Open PR");
        assert_eq!(
            words(state(PushState::Ahead(1))).status,
            "feat/x → master · 1 commit to push"
        );
        assert_eq!(
            words(state(PushState::Ahead(3))).status,
            "feat/x → master · 3 commits to push"
        );

        let mut dirty = state(PushState::UpToDate);
        dirty.uncommitted = true;
        dirty.base = None;
        assert_eq!(
            words(dirty).status,
            "feat/x → the default branch · uncommitted changes are not included"
        );
    }

    #[test]
    fn the_pr_bar_is_off_with_a_reason_and_an_unread_branch_is_its_own_state() {
        let mut on_base = state(PushState::UpToDate);
        on_base.branch = "master".into();
        on_base.remote_branch = "master".into();
        let off = words(on_base);
        assert!(!off.enabled);
        assert!(off.status.starts_with("On master"));

        let mut local = state(PushState::UpToDate);
        local.github = None;
        let off = words(local);
        assert!(!off.enabled);
        assert!(off.status.contains("not a GitHub remote"));

        let off = pr_words(&Ok(PrOutcome::Unavailable("No branch".into())));
        assert_eq!((off.status.as_str(), off.enabled), ("No branch", false));
        let unread = pr_words(&Err("git timed out".into()));
        assert!(!unread.enabled);
        assert_eq!(unread.status, "Could not read the branch: git timed out");
    }

    #[test]
    fn commit_off_names_why_and_which_reasons_hide_the_bar() {
        assert_eq!(commit_off(true, 2, 2, None, false), None);
        assert_eq!(
            commit_off(false, 2, 2, None, false),
            Some(CommitOff::OtherBase)
        );
        assert_eq!(
            commit_off(true, 0, 0, None, false),
            Some(CommitOff::NoChanges)
        );
        assert_eq!(
            commit_off(true, 2, 2, Some(InProgress::Rebase), true),
            Some(CommitOff::InProgress(InProgress::Rebase))
        );
        assert_eq!(commit_off(true, 2, 2, None, true), Some(CommitOff::Pushing));
        assert_eq!(
            commit_off(true, 2, 0, None, false),
            Some(CommitOff::NothingChosen)
        );
        let every = [
            CommitOff::OtherBase,
            CommitOff::NoChanges,
            CommitOff::InProgress(InProgress::Merge),
            CommitOff::Pushing,
            CommitOff::NothingChosen,
        ];
        for off in every {
            // Exhaustive: a new reason fails to compile until it is placed here.
            let hides = match off {
                CommitOff::OtherBase | CommitOff::NoChanges => true,
                CommitOff::InProgress(_) | CommitOff::Pushing | CommitOff::NothingChosen => false,
            };
            assert_eq!(off.hides_bar(), hides, "{off:?}");
            assert!(!off.reason().is_empty());
        }
        assert_eq!(chosen_words(1, 1), "1 file to commit");
        assert_eq!(chosen_words(3, 3), "All 3 files to commit");
        assert_eq!(chosen_words(2, 3), "2 of 3 files to commit");
    }

    fn section(path: &str, outcome: Result<DiffOutcome, String>) -> WorktreeSection {
        WorktreeSection {
            path: PathBuf::from(path),
            title: path.to_owned(),
            detail: "linked worktree".to_owned(),
            outcome,
            merge: None,
            git_dir: Some(PathBuf::from(path).join(".git")),
        }
    }

    #[test]
    fn a_sections_actions_show_only_where_they_apply() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let asked = Rc::new(RefCell::new(Vec::new()));
        let merges = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&asked);
        panel.connect_commit(move |ask| seen.borrow_mut().push(ask));
        let seen = Rc::clone(&merges);
        panel.connect_section_merge(move |ask| seen.borrow_mut().push(ask));
        let merge = SectionMerge {
            branch: "feat/x".into(),
            base: "main".into(),
            main_toplevel: PathBuf::from("/repo"),
        };
        let mut on_branch = section("/w/branch", ready(&["b.rs", "c.rs"]));
        on_branch.merge = Some(merge.clone());
        let detached = section("/w/detached", ready(&["d.rs"]));
        let mut unavailable = section("/w/gone", Ok(DiffOutcome::Unavailable("gone".into())));
        unavailable.merge = Some(merge.clone());

        let generation = panel.begin();
        assert_eq!(panel.base(), DiffBase::Uncommitted);
        panel.show(generation, ready(&["a.rs"]));
        panel.show_others(
            generation,
            vec![on_branch.clone(), detached.clone(), unavailable],
            None,
        );
        assert_eq!(panel.section_actions("/w/gone"), (None, None));
        let (commit, merge_button) = panel.section_actions("/w/branch");
        let commit = commit.expect("a Commit on the Uncommitted base");
        let merge_button = merge_button.expect("a Merge for a worktree on a branch");
        assert_eq!(commit.label().as_deref(), Some("Commit…"));
        assert_eq!(merge_button.label().as_deref(), Some("Merge into main…"));
        let (commit_d, merge_d) = panel.section_actions("/w/detached");
        assert!(commit_d.is_some());
        assert!(merge_d.is_none(), "no branch, no merge");

        commit.emit_clicked();
        assert_eq!(asked.borrow().len(), 1);
        let ask = asked.borrow()[0].clone();
        assert_eq!(ask.repo, PathBuf::from("/w/branch"));
        assert_eq!(
            ask.worktree,
            Some(SectionCheckout {
                title: "/w/branch".into(),
                git_dir: PathBuf::from("/w/branch/.git"),
            })
        );
        assert!(panel.shows_section(
            std::path::Path::new("/w/branch"),
            std::path::Path::new("/w/branch/.git")
        ));
        assert!(!panel.shows_section(
            std::path::Path::new("/w/branch"),
            std::path::Path::new("/r/.git")
        ));
        assert_eq!(
            ask.files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["b.rs", "c.rs"]
        );
        assert!(ask.patches.is_empty());
        assert!(!commit.is_sensitive() && !merge_button.is_sensitive());
        commit.emit_clicked();
        assert_eq!(asked.borrow().len(), 1, "one press, one dialog");
        panel.set_section_busy(std::path::Path::new("/w/branch"), false);
        assert!(commit.is_sensitive() && merge_button.is_sensitive());
        merge_button.emit_clicked();
        assert_eq!(
            merges.borrow().as_slice(),
            [SectionMergeAsk {
                path: PathBuf::from("/w/branch"),
                title: "/w/branch".into(),
                merge: merge.clone(),
            }]
        );
        panel.set_section_busy(std::path::Path::new("/w/branch"), false);
        assert!(!panel.undo_offered());

        panel.select_base(DiffBase::LastTurn);
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_others(generation, vec![on_branch, detached], None);
        let (commit, merge_button) = panel.section_actions("/w/branch");
        assert!(
            commit.is_none(),
            "commits are made from the Uncommitted view only"
        );
        assert!(merge_button.is_some());
        assert_eq!(panel.section_actions("/w/detached"), (None, None));

        let mut unread = section("/w/unread", ready(&["e.rs"]));
        unread.git_dir = None;
        panel.select_base(DiffBase::Uncommitted);
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_others(generation, vec![unread], None);
        assert_eq!(
            panel.section_actions("/w/unread"),
            (None, None),
            "no checkout read, no commit"
        );
    }

    #[test]
    fn a_clean_worktree_that_can_merge_keeps_its_section() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let mut clean_branch = section("/w/merge-me", ready(&[]));
        clean_branch.merge = Some(SectionMerge {
            branch: "feat/x".into(),
            base: "main".into(),
            main_toplevel: PathBuf::from("/repo"),
        });
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_others(
            generation,
            vec![
                clean_branch,
                section("/w/quiet", ready(&[])),
                section("/w/busy", ready(&["b.rs"])),
            ],
            None,
        );
        assert_eq!(panel.other_sections(), 2);
        let (commit, merge) = panel.section_actions("/w/merge-me");
        assert!(commit.is_none(), "nothing to commit");
        assert_eq!(
            merge.and_then(|m| m.label()).as_deref(),
            Some("Merge into main…")
        );
        let mut quiet_lines = Vec::new();
        let mut child = panel.others.first_child();
        while let Some(widget) = child {
            if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                quiet_lines.push(label.text().to_string());
            }
            child = widget.next_sibling();
        }
        assert_eq!(quiet_lines, [quiet_words(1)]);
    }

    #[test]
    fn quiet_worktrees_are_counted_in_one_line() {
        assert_eq!(quiet_words(1), "1 other worktree, no changes");
        assert_eq!(quiet_words(3), "3 other worktrees, no changes");
        assert_eq!(section_summary(&Err("x".into())), "Git failed: x");
        assert_eq!(section_summary(&ready(&[])), "No changes");
    }

    #[test]
    fn other_worktrees_with_changes_get_a_section_and_the_rest_are_left_out() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_others(
            generation,
            vec![
                section("/w/one", ready(&["b.rs", "c.rs"])),
                section("/w/clean", ready(&[])),
                section("/w/later", Ok(DiffOutcome::Unavailable("not yet".into()))),
                section("/w/broken", Err("bad object".into())),
            ],
            None,
        );
        assert_eq!(panel.other_sections(), 3);
        assert!(panel.own_heading.is_visible());
        assert!(!panel.own_status.is_visible());
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));

        panel.show_others(generation, Vec::new(), None);
        assert_eq!(panel.other_sections(), 0);
        assert!(!panel.own_heading.is_visible());
    }

    #[test]
    fn an_incomplete_session_says_so_under_the_sections() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        let others = vec![section("/w/one", ready(&["b.rs"]))];
        panel.show_others(generation, others.clone(), Some(INCOMPLETE_WORDS));
        assert_eq!(
            panel.other_captions(),
            ["Some of this session's worktrees may not be listed"]
        );
        panel.show_others(generation, others.clone(), None);
        assert!(panel.other_captions().is_empty());
        panel.show_others(generation, Vec::new(), Some(INCOMPLETE_WORDS));
        assert_eq!(panel.other_captions(), [INCOMPLETE_WORDS]);
        assert!(panel.others.is_visible());
        panel.show_others(
            generation,
            vec![section("/w/clean", ready(&[]))],
            Some(INCOMPLETE_WORDS),
        );
        assert_eq!(panel.other_captions(), [INCOMPLETE_WORDS]);
        assert!(panel.others.is_visible());
        panel.show_others(generation, Vec::new(), None);
        assert!(!panel.others.is_visible());
    }

    #[test]
    fn a_clean_own_folder_still_shows_the_caption_of_an_incomplete_session() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, ready(&[]));
        panel.show_others(generation, Vec::new(), Some(INCOMPLETE_WORDS));
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));
        assert!(panel.others.is_visible());
        assert!(panel.own_status.is_visible());
        panel.show_others(
            generation,
            vec![section("/w/clean", ready(&[]))],
            Some(INCOMPLETE_WORDS),
        );
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));
        assert_eq!(panel.other_captions(), [INCOMPLETE_WORDS]);
        panel.show_others(generation, Vec::new(), None);
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("status"));
    }

    #[test]
    fn a_session_line_says_how_many_worktrees_it_leaves_out() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let stat = crate::git::SessionStat {
            files: 0,
            added: 0,
            deleted: 0,
        };
        panel.set_session_stat(Some(stat), 0);
        assert_eq!(panel.session_total.text(), "This session: no files changed");
        panel.set_session_stat(Some(stat), 2);
        assert_eq!(
            panel.session_total.text(),
            "This session: no files changed · 2 other worktrees not counted"
        );
    }

    #[test]
    fn an_own_folder_with_nothing_to_show_says_so_inline_while_others_are_listed() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, ready(&[]));
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("status"));
        panel.show_others(generation, vec![section("/w/one", ready(&["b.rs"]))], None);
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));
        assert!(panel.own_status.is_visible());
        assert_eq!(panel.own_status.text(), "No changes");
        assert!(!panel.own_actions.is_visible());

        let next = panel.begin();
        panel.show_others(generation, Vec::new(), None);
        assert_eq!(panel.other_sections(), 1);
        panel.show(next, ready(&["a.rs"]));
        assert!(!panel.own_status.is_visible());
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));
    }

    #[test]
    fn an_inline_own_status_keeps_its_retry() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, Err("index.lock exists".into()));
        panel.show_others(generation, vec![section("/w/one", ready(&["b.rs"]))], None);
        assert_eq!(panel.stack.visible_child_name().as_deref(), Some("diff"));
        assert!(panel.own_actions.is_visible());
        assert!(panel.own_retry.is_visible());
        assert!(!panel.own_uncommitted.is_visible());
        let pressed = Rc::new(Cell::new(false));
        let seen = pressed.clone();
        panel.retry.connect_clicked(move |_| seen.set(true));
        panel.own_retry.emit_clicked();
        assert!(pressed.get());
    }

    fn ready(paths: &[&str]) -> Result<DiffOutcome, String> {
        let numstat: Vec<u8> = paths
            .iter()
            .flat_map(|p| format!("1\t0\t{p}\0").into_bytes())
            .collect();
        Ok(DiffOutcome::Ready(TabDiff {
            stats: crate::diff::parse_numstat(&numstat),
            text: String::new(),
            omitted_lines: 0,
            too_large: false,
            undo_to: None,
            from: "HEAD".into(),
            to_checkpoint: None,
        }))
    }

    /// The tick boxes of the rows on show, with their states.
    fn ticks(panel: &DiffPanel) -> Vec<(String, bool)> {
        panel
            .commit
            .ticks
            .borrow()
            .iter()
            .filter_map(|(check, path)| check.upgrade().map(|c| (path.clone(), c.is_active())))
            .collect()
    }

    /// GTK: run from the window's construction test. The commit bar shows only for the
    /// Uncommitted view of a repository with changes, the ticks survive a refresh, untick-all
    /// turns Commit off, a merge or a push in flight turns it off with the reason, a refresh
    /// mid-commit keeps it busy, and Commit hands over the ticked files.
    #[test]
    fn the_merge_bar_names_the_base_or_says_it_is_not_recorded() {
        let named = MergeOffer {
            branch: "feat/x".into(),
            base: Some("main".into()),
        };
        assert_eq!(
            named.words(),
            (
                "Worktree branch feat/x → main".to_owned(),
                "Merge into main…".to_owned()
            )
        );
        let unnamed = MergeOffer {
            base: None,
            ..named
        };
        assert_eq!(unnamed.words().1, "Merge Back…");
        assert!(unnamed.words().0.ends_with("the main checkout's branch"));
    }

    /// GTK: run from the window's construction test. The bar shows only for a worktree; one
    /// press asks once, and the button stays off until the dialog is up and while a merge runs.
    pub(crate) fn the_merge_bar_shows_only_for_a_worktree() {
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let presses = Rc::new(Cell::new(0));
        let seen = Rc::clone(&presses);
        panel.connect_merge(move || seen.set(seen.get() + 1));
        let generation = panel.begin();
        panel.show_merge(generation, None);
        assert_eq!(panel.merge_view(), None, "not a worktree: no bar");
        let offer = MergeOffer {
            branch: "feat/x".into(),
            base: Some("main".into()),
        };
        // A stale refresh changes nothing.
        let newer = panel.begin();
        panel.show_merge(generation, Some(offer.clone()));
        assert_eq!(panel.merge_view(), None);
        panel.show_merge(newer, Some(offer));
        assert_eq!(
            panel.merge_view(),
            Some((
                "Worktree branch feat/x → main".to_owned(),
                "Merge into main…".to_owned(),
                true,
                false
            ))
        );
        panel.press_merge();
        panel.press_merge();
        assert_eq!(presses.get(), 1, "one press, one dialog");
        assert_eq!(panel.merge_view().map(|v| v.2), Some(false));
        panel.set_merge_preparing(false);
        panel.set_merging(true);
        assert_eq!(panel.merge_view().map(|v| (v.2, v.3)), Some((false, true)));
        panel.press_merge();
        assert_eq!(presses.get(), 1, "not while a merge runs");
        panel.set_merging(false);
        assert_eq!(panel.merge_view().map(|v| (v.2, v.3)), Some((true, false)));
    }

    /// The panel's Activity page holds the thread's summary: the switch shows it, it then is
    /// what F6 reaches in the panel, it follows the thread's events, and the pop-out still
    /// moves only Changes.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_the_activity_page_shows_the_threads_summary() {
        let ctx = crate::testutil::native_init();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let view = crate::chat::view::ChatView::new(crate::chat::view::demo::demo_backend());
        let summary = view.activity_summary().expect("a summary");
        panel.set_activity(&summary);
        let window = gtk4::Window::new();
        window.set_default_size(420, 640);
        window.set_child(Some(&panel.root));
        window.present();
        crate::testutil::settle(&ctx);
        assert!(!panel.activity_shown(), "the panel opens on Changes");
        assert_eq!(
            panel.region_root(),
            panel.content.clone().upcast::<gtk4::Widget>()
        );
        panel.show_activity(true);
        crate::testutil::settle(&ctx);
        assert!(panel.activity_shown());
        assert!(summary.is_mapped());
        assert!(panel.region_root().is_ancestor(&panel.root));
        assert_ne!(
            panel.region_root(),
            panel.content.clone().upcast::<gtk4::Widget>()
        );
        // The thread's history reaches the summary once replayed.
        view.replay(&crate::chat::view::demo::DemoBackend::script_envelopes());
        crate::testutil::settle(&ctx);
        let texts: Vec<String> = crate::testutil::descendants(&summary)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk4::Label>().ok())
            .map(|l| l.label().to_string())
            .collect();
        assert!(
            texts.iter().any(|t| t.starts_with("Turn 1")),
            "the session strip lists the turns: {texts:?}"
        );
        panel.show_activity(false);
        crate::testutil::settle(&ctx);
        assert!(!panel.activity_shown());
        window.destroy();
    }

    /// The Images page gathers every image in the thread as a tile, once the history is
    /// replayed, and F6 reaches it while it is the page shown.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_the_images_page_shows_every_image_in_the_thread() {
        let ctx = crate::testutil::native_init();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let view = crate::chat::view::ChatView::new(crate::chat::view::demo::demo_backend());
        let gallery = view.image_gallery().expect("a gallery");
        assert_eq!(view.image_gallery().as_ref(), Some(&gallery), "built once");
        panel.set_images(&gallery);
        let window = gtk4::Window::new();
        window.set_default_size(420, 640);
        window.set_child(Some(&panel.root));
        window.present();
        crate::testutil::settle(&ctx);
        // Replayed while the page is hidden: shown, it catches up. The refs name no stored
        // blob, so each tile says it is unavailable; the page still lists them.
        use agent_core::attachment::{user_message_input, AttachmentKind, AttachmentRef, Origin};
        use agent_core::event::{Envelope, Event, ItemKind};
        let image = |c: char, origin| AttachmentRef {
            id: c.to_string().repeat(64),
            kind: AttachmentKind::Image,
            mime: "image/png".into(),
            width: 640,
            height: 480,
            bytes: 1000,
            name: None,
            origin,
        };
        view.replay(&[
            Envelope::item_started(
                "u",
                ItemKind::UserMessage,
                "",
                user_message_input(false, &[image('a', Origin::User), image('b', Origin::User)]),
                None,
            ),
            Envelope::item_started("read", ItemKind::FileRead, "Read", None, None),
            Envelope::new(Event::Attachments {
                refs: vec![image('c', Origin::ToolResult)],
            })
            .item("read"),
        ]);
        panel.show_images();
        crate::testutil::settle(&ctx);
        assert!(gallery.is_mapped());
        assert_eq!(
            panel.region_root(),
            panel.images_page.clone().upcast::<gtk4::Widget>()
        );
        let tiles = crate::testutil::descendants(&gallery)
            .into_iter()
            .filter(|w| w.has_css_class("gallery-tile"))
            .count();
        assert_eq!(tiles, 3);
        window.destroy();
    }

    #[test]
    fn draft_request_requires_the_selected_files() {
        crate::testutil::adw_init().unwrap();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs", "b.rs"]));
        panel.show_commit(generation, Some(PathBuf::from("/repo")), None);
        let (files, patches) = panel.commit.chosen_split();
        let ask = CommitAsk {
            repo: PathBuf::from("/repo"),
            files,
            patches,
            listed: 2,
            worktree: None,
        };
        panel.set_draft_request(ask.clone(), 42);
        assert_eq!(panel.draft_request(&ask), Some(42));
        let tick = panel.commit.ticks.borrow()[0].0.upgrade().unwrap();
        tick.set_active(false);
        assert_eq!(panel.draft_request(&ask), None);
        tick.set_active(true);
        assert_eq!(panel.draft_request(&ask), Some(42));
    }

    pub(crate) fn the_commit_bar_follows_the_view_and_the_ticks() {
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let asked = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&asked);
        panel.connect_commit(move |ask| *seen.borrow_mut() = Some(ask));
        let repo = PathBuf::from("/repo");

        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs", "b.rs", "c.rs"]));
        assert_eq!(panel.commit_view(), None, "no repository known yet");
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(
            panel.commit_view(),
            Some(("All 3 files to commit".to_owned(), true, false))
        );
        assert_eq!(ticks(&panel).len(), 3);

        // Untick one: the count follows, and the choice survives a refresh.
        if let Some(check) = panel.commit.ticks.borrow()[1].0.upgrade() {
            check.set_active(false);
        }
        assert_eq!(
            panel.commit_view().map(|v| v.0),
            Some("2 of 3 files to commit".to_owned())
        );
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs", "b.rs", "c.rs", "d.rs"]));
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(
            ticks(&panel),
            vec![
                ("a.rs".to_owned(), true),
                ("b.rs".to_owned(), false),
                ("c.rs".to_owned(), true),
                ("d.rs".to_owned(), true),
            ],
            "a new file starts ticked; the one left out stays out"
        );
        panel.commit.button.emit_clicked();
        let ask = asked
            .borrow_mut()
            .take()
            .expect("Commit hands the files over");
        assert_eq!(ask.repo, repo);
        assert_eq!(ask.listed, 4);
        let paths: Vec<&str> = ask.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "c.rs", "d.rs"]);
        // Until the window has its dialog up, the button is off: one press, one dialog.
        assert_eq!(panel.commit_view().map(|v| v.1), Some(false));
        panel.commit.button.emit_clicked();
        assert!(asked.borrow().is_none(), "a second press opens nothing");
        panel.set_preparing(false);
        assert_eq!(panel.commit_view().map(|v| v.1), Some(true));

        // Untick everything with the bar's own box: Commit is off, and says why.
        panel.commit.all.set_active(true);
        panel.commit.all.set_active(false);
        assert_eq!(
            panel.commit_view(),
            Some((CommitOff::NothingChosen.reason().to_owned(), false, false))
        );
        panel.commit.all.set_active(true);
        assert_eq!(panel.commit_view().map(|v| v.1), Some(true));

        // A merge half done, or a push in flight: shown, but off, with the reason.
        panel.show_commit(generation, Some(repo.clone()), Some(InProgress::Merge));
        assert_eq!(
            panel.commit_view(),
            Some((InProgress::Merge.reason().to_owned(), false, false))
        );
        panel.show_commit(generation, Some(repo.clone()), None);
        panel.set_pushing(true);
        assert_eq!(panel.commit_view().map(|v| v.1), Some(false));
        panel.set_pushing(false);

        // A commit running: busy, and a refresh landing meanwhile keeps it so.
        panel.set_committing(true);
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(panel.commit_view().map(|v| (v.1, v.2)), Some((false, true)));
        panel.commit.button.emit_clicked();
        assert!(asked.borrow().is_none(), "no second commit while one runs");
        // A refresh that finds git busy (the commit holds its lock) keeps the bar and its state.
        let generation = panel.begin();
        panel.show(
            generation,
            Ok(DiffOutcome::Unavailable("Git is busy".into())),
        );
        assert_eq!(
            panel.commit_view(),
            Some(("Committing the chosen files…".to_owned(), false, true))
        );
        panel.set_committing(false);
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(panel.commit_view().map(|v| (v.1, v.2)), Some((true, false)));

        // A name that is not valid UTF-8 (decoded with U+FFFD) has a tick box that is off, and
        // is never handed over.
        let generation = panel.begin();
        panel.show(generation, ready(&["caf\u{FFFD}.rs", "a.rs"]));
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(ticks(&panel), vec![("a.rs".to_owned(), true)]);
        assert_eq!(
            panel.commit_view().map(|v| v.0),
            Some("1 file to commit".to_owned())
        );

        // Clean, or another view: no bar.
        let generation = panel.begin();
        panel.show(generation, ready(&[]));
        panel.show_commit(generation, Some(repo.clone()), None);
        assert_eq!(panel.commit_view(), None);
        panel.base.set_selected(2);
        let generation = panel.begin();
        panel.show(generation, ready(&["a.rs"]));
        panel.show_commit(generation, Some(repo), None);
        assert_eq!(panel.commit_view(), None);
        assert!(
            ticks(&panel).is_empty(),
            "no tick boxes outside Uncommitted"
        );

        // The message draft is kept for the tab.
        panel.set_commit_draft("Half written");
        assert_eq!(panel.commit_draft(), "Half written");

        per_hunk_ticks_build_patches_and_update_parent();
    }

    fn per_hunk_ticks_build_patches_and_update_parent() {
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let asked = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&asked);
        panel.connect_commit(move |ask| *seen.borrow_mut() = Some(ask));
        let repo = PathBuf::from("/repo");

        let diff_text = "\
diff --git a/multi.rs b/multi.rs
index 1111111..2222222 100644
--- a/multi.rs
+++ b/multi.rs
@@ -1,3 +1,4 @@ fn one()
 a
+b
 c
 d
@@ -20,3 +21,2 @@ fn two()
 x
-y
 z
diff --git a/whole.rs b/whole.rs
index 3333333..4444444 100644
--- a/whole.rs
+++ b/whole.rs
@@ -1,2 +1,3 @@
 p
+q
 r
";
        let numstat = b"1\t1\tmulti.rs\x001\t0\twhole.rs\0";
        let generation = panel.begin();
        panel.show(
            generation,
            Ok(DiffOutcome::Ready(TabDiff {
                stats: crate::diff::parse_numstat(numstat),
                text: diff_text.to_owned(),
                omitted_lines: 0,
                too_large: false,
                undo_to: None,
                from: "HEAD".into(),
                to_checkpoint: None,
            })),
        );
        panel.show_commit(generation, Some(repo), None);

        assert_eq!(
            panel
                .commit
                .hunk_groups
                .borrow()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["multi.rs"]
        );

        let mut child = panel.files.first_child();
        while let Some(widget) = child {
            if let Ok(expander) = widget.clone().downcast::<gtk4::Expander>() {
                expander.set_expanded(true);
            }
            child = widget.next_sibling();
        }
        let hticks = panel.commit.hunk_ticks.borrow().clone();
        assert_eq!(hticks.len(), 2);
        let h0 = hticks[0].0.upgrade().expect("hunk 0");
        let h1 = hticks[1].0.upgrade().expect("hunk 1");
        assert!(h0.is_active() && h1.is_active());

        // Untick hunk 0: parent file checkbox turns inconsistent, partial patch is built.
        h0.set_active(false);
        let f_multi = panel.commit.ticks.borrow()[0]
            .0
            .upgrade()
            .expect("file tick");
        assert!(f_multi.is_inconsistent() && !f_multi.is_active());
        assert!(panel.commit.all.is_inconsistent());
        assert_eq!(
            panel.commit_view().map(|v| v.0),
            Some("2 of 2 files (selected hunks) to commit".to_owned())
        );

        panel.commit.button.emit_clicked();
        let ask = asked.borrow_mut().take().expect("partial commit ask");
        panel.set_preparing(false);
        assert_eq!(
            ask.files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["whole.rs"]
        );
        assert_eq!(ask.patches.len(), 1);
        assert_eq!(ask.patches[0].path, "multi.rs");
        assert_eq!((ask.patches[0].chosen, ask.patches[0].total), (1, 2));
        assert!(ask.patches[0].patch.contains("fn two()"));
        assert!(!ask.patches[0].patch.contains("fn one()"));

        // Untick hunk 1 too: multi.rs is excluded completely.
        h1.set_active(false);
        assert!(!f_multi.is_inconsistent() && !f_multi.is_active());
        assert_eq!(
            panel.commit_view().map(|v| v.0),
            Some("1 of 2 files to commit".to_owned())
        );

        // Re-tick hunk 0 alone while whole file was unticked: hunk 1 stays off.
        h0.set_active(true);
        assert!(!h1.is_active());
        assert!(f_multi.is_inconsistent());

        // Re-tick whole file checkbox: both hunks re-tick and partial patches disappear.
        f_multi.set_active(true);
        assert!(h0.is_active() && h1.is_active());
        assert!(!f_multi.is_inconsistent());
        assert_eq!(
            panel.commit_view().map(|v| v.0),
            Some("All 2 files to commit".to_owned())
        );

        // Exclude hunk two by identity, then refresh with hunk one reverted (shifting +21 -> +20)
        // and introducing a third hunk: exclusion stays on two even after its coordinates shift.
        h1.set_active(false);
        let diff_reverted = "\
diff --git a/multi.rs b/multi.rs
index 1111111..2222222 100644
--- a/multi.rs
+++ b/multi.rs
@@ -20,3 +20,2 @@ fn two()
 x
-y
 z
@@ -40,2 +39,3 @@ fn three()
 m
+n
 o
";
        let g2 = panel.begin();
        panel.show(
            g2,
            Ok(DiffOutcome::Ready(TabDiff {
                stats: crate::diff::parse_numstat(b"1\t1\tmulti.rs\0"),
                text: diff_reverted.to_owned(),
                omitted_lines: 0,
                too_large: false,
                undo_to: None,
                from: "HEAD".into(),
                to_checkpoint: None,
            })),
        );
        panel.show_commit(g2, Some(PathBuf::from("/repo")), None);
        panel.commit.button.emit_clicked();
        let ask2 = asked.borrow_mut().take().expect("identity-preserved ask");
        panel.set_preparing(false);
        assert_eq!(ask2.patches.len(), 1);
        assert!(ask2.patches[0].patch.contains("fn three()"));
        assert!(!ask2.patches[0].patch.contains("fn two()"));

        // Two hunks shrink to one while hunk two is still excluded: the remaining excluded hunk
        // keeps the whole file unticked rather than silently re-selecting it.
        let diff_single = "\
diff --git a/multi.rs b/multi.rs
index 1111111..2222222 100644
--- a/multi.rs
+++ b/multi.rs
@@ -20,3 +20,2 @@ fn two()
 x
-y
 z
";
        let g3 = panel.begin();
        panel.show(
            g3,
            Ok(DiffOutcome::Ready(TabDiff {
                stats: crate::diff::parse_numstat(b"0\t1\tmulti.rs\0"),
                text: diff_single.to_owned(),
                omitted_lines: 0,
                too_large: false,
                undo_to: None,
                from: "HEAD".into(),
                to_checkpoint: None,
            })),
        );
        panel.show_commit(g3, Some(PathBuf::from("/repo")), None);
        assert_eq!(
            panel.commit_view(),
            Some((CommitOff::NothingChosen.reason().to_owned(), false, false))
        );
    }

    /// A one-file diff of `path` whose hunk starts at `at` (rows: four header rows, the hunk,
    /// then ` keep`, `-old one`, `-old two`, `+<added>`, ` tail`).
    fn one_file(path: &str, at: u32, added: &str) -> Result<DiffOutcome, String> {
        let text = format!(
            "diff --git a/{path} b/{path}\nindex 1..2 100644\n--- a/{path}\n+++ b/{path}\n\
             @@ -{at},4 +{at},3 @@\n keep\n-old one\n-old two\n+{added}\n tail\n"
        );
        Ok(DiffOutcome::Ready(TabDiff {
            stats: crate::diff::parse_numstat(format!("1\t2\t{path}\0").as_bytes()),
            text,
            omitted_lines: 0,
            too_large: false,
            undo_to: None,
            from: "HEAD".into(),
            to_checkpoint: None,
        }))
    }

    /// Writes `note` in an open note editor and presses its Save.
    fn save_note(popover: &gtk4::Popover, note: &str) {
        let root = popover.clone().upcast::<gtk4::Widget>();
        let entry: gtk4::TextView =
            crate::testutil::find_first(&root).expect("the editor has an entry");
        entry.buffer().set_text(note);
        let save = crate::testutil::find_all::<gtk4::Button>(&root)
            .into_iter()
            .find(|b| b.label().as_deref() == Some("Save"))
            .expect("Save");
        assert!(save.is_sensitive());
        save.emit_clicked();
    }

    /// GTK: run from the window's construction test. Comments are made from a selection in a
    /// file's view, refused on header lines, marked, kept redacted and written whole after every
    /// change, restored from the store, re-anchored when the diff moves or changes, and sent as
    /// one composed, fenced message, after which they are gone; a failed send keeps them.
    pub(crate) fn comments_are_kept_anchored_and_sent_as_one_review() {
        let ctx = glib::MainContext::default();
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let window = adw::Window::builder()
            .default_width(700)
            .default_height(700)
            .content(&panel.root)
            .build();
        panel.set_shown(true);
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || panel
            .root
            .is_mapped()));

        type Written = Vec<(String, Vec<agent_kit::store::ReviewDraft>)>;
        let saved: Rc<RefCell<Written>> = Rc::default();
        let log = Rc::clone(&saved);
        panel.connect_review_persist(move |thread, drafts| log.borrow_mut().push((thread, drafts)));
        let sent: Rc<RefCell<Vec<String>>> = Rc::default();
        let refuse = Rc::new(Cell::new(false));
        let (log, no) = (Rc::clone(&sent), Rc::clone(&refuse));
        panel.connect_send_review(move |text| {
            if no.get() {
                return Err("the thread is not open".into());
            }
            log.borrow_mut().push(text);
            Ok(())
        });

        // No thread: no Comment button and no bar.
        let generation = panel.begin();
        panel.show(generation, one_file("a.rs", 10, "new one"));
        let button = |panel: &DiffPanel| {
            crate::testutil::find_by_class::<gtk4::Button>(
                panel.files.upcast_ref(),
                "diff-comment-button",
            )
            .expect("the row has a Comment button")
        };
        assert!(!button(&panel).is_visible());
        assert_eq!(panel.review.bar_view(), None);

        // Bound, with one stored comment: it is shown at its lines, and nothing is written back.
        assert!(panel.bind_review("t1"));
        assert!(!panel.bind_review("t2"), "a panel's thread never changes");
        assert!(button(&panel).is_visible());
        let stored = agent_kit::store::ReviewDraft {
            path: "a.rs".into(),
            side: crate::diff::Side::New,
            start_line: 11,
            end_line: 11,
            quoted: vec!["+new one".into()],
            note: "Stored note".into(),
            diff_base: "uncommitted".into(),
            created_at: 1,
        };
        panel.restore_review("t2", vec![stored.clone()]);
        assert_eq!(
            panel.review.bar_view(),
            None,
            "another thread's drafts are not taken"
        );
        panel.restore_review("t1", vec![stored]);
        assert!(saved.borrow().is_empty());
        assert_eq!(
            panel.review.bar_view(),
            Some(("1 comment".to_owned(), true))
        );

        // Expanding the row builds its view, with the stored comment's line marked.
        panel.file_expanders()[0].set_expanded(true);
        assert_eq!(panel.review.marked_rows("a.rs"), vec![8]);
        let view = panel.review.view_of("a.rs").expect("view");
        assert!(
            view.is_cursor_visible(),
            "a caret, for choosing lines by keyboard"
        );
        assert!(!button(&panel).is_sensitive(), "nothing selected yet");
        assert!(crate::testutil::pump_until(&ctx, 5, || view.is_mapped()));

        // Header lines alone are refused, with the reason.
        let buffer = view.buffer();
        let line = |n: i32| buffer.iter_at_line(n).expect("line");
        buffer.select_range(&line(0), &line(3));
        assert!(button(&panel).is_sensitive());

        // A collapsed row's view is off screen: Comment is off and opens nothing.
        panel.file_expanders()[0].set_expanded(false);
        assert!(crate::testutil::pump_until(&ctx, 5, || !view.is_mapped()));
        assert!(!button(&panel).is_sensitive());
        assert!(panel.review.comment_on("a.rs").is_none());
        panel.file_expanders()[0].set_expanded(true);
        assert!(crate::testutil::pump_until(&ctx, 5, || view.is_mapped()));
        buffer.select_range(&line(0), &line(3));
        assert!(button(&panel).is_sensitive());
        let refused = panel.review.comment_on("a.rs").expect("a popover");
        assert_eq!(
            crate::testutil::label_texts(refused.upcast_ref()),
            vec!["Select changed or context lines".to_owned()]
        );
        refused.popdown();

        // Rows 5 and 6 (the selection ends at the start of row 7): a comment with a secret.
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        buffer.select_range(&line(5), &line(7));
        let editor = panel.review.comment_on("a.rs").expect("the editor");
        save_note(&editor, &format!("Rotate {token} here"));
        {
            let saved = saved.borrow();
            let (thread, drafts) = saved.last().expect("written after the change");
            assert_eq!(thread, "t1");
            assert_eq!(drafts.len(), 2, "the stored comment and the new one, whole");
            let made = drafts
                .iter()
                .find(|d| d.start_line == 10)
                .expect("the new one");
            assert_eq!((made.end_line, made.side), (10, crate::diff::Side::New));
            assert_eq!(made.quoted, vec![" keep".to_owned(), "-old one".to_owned()]);
            assert!(!made.note.contains(token), "kept redacted: {}", made.note);
            assert_eq!(made.diff_base, "uncommitted");
        }
        assert_eq!(panel.review.marked_rows("a.rs"), vec![5, 6, 8]);
        assert_eq!(
            panel.review.bar_view(),
            Some(("2 comments".to_owned(), true))
        );
        assert!(crate::testutil::button_problems(panel.content.upcast_ref(), 24).is_empty());
        assert!(crate::testutil::icon_only_without_label(panel.content.upcast_ref()).is_empty());

        // Three lines inserted above: both comments move with their lines.
        let generation = panel.begin();
        panel.show(generation, one_file("a.rs", 13, "new one"));
        assert_eq!(
            panel.review.located(),
            vec![
                ("a.rs".to_owned(), crate::diff::Located::Moved, 13, 13),
                ("a.rs".to_owned(), crate::diff::Located::Moved, 14, 14),
            ]
        );
        // The added line changed: that comment is not in this diff, but kept.
        let generation = panel.begin();
        panel.show(generation, one_file("a.rs", 13, "newer one"));
        assert_eq!(
            panel.review.bar_view().map(|v| v.0),
            Some("2 comments · 1 not in this diff".to_owned())
        );
        panel.file_expanders()[0].set_expanded(true);
        assert_eq!(panel.review.marked_rows("a.rs"), vec![5, 6]);

        // A send that fails keeps every comment and says why.
        refuse.set(true);
        panel.review.send_now();
        assert_eq!(
            panel.review.bar_view().map(|v| v.0),
            Some("2 comments · 1 not in this diff · Could not send the review: the thread is not open".to_owned())
        );
        assert_eq!(panel.review.drafts().len(), 2);

        // Sent: one message, fenced and redacted; then they are gone, and the store is told.
        refuse.set(false);
        let writes = saved.borrow().len();
        let send = crate::testutil::find_by_class::<gtk4::Button>(
            panel.content.upcast_ref(),
            "diff-send-review",
        )
        .expect("Send Review");
        send.emit_clicked();
        let texts = sent.borrow().clone();
        assert_eq!(texts.len(), 1, "one message for the whole review");
        let text = &texts[0];
        assert!(
            text.starts_with("Review comments on your changes (2)."),
            "{text}"
        );
        assert!(text.contains("1. a.rs, line 13 (new side)\n```\n keep\n-old one\n```"));
        assert!(text.contains("2. a.rs, no longer at these lines (was line 11, new side)"));
        assert!(!text.contains(token));
        assert!(panel.review.drafts().is_empty());
        assert_eq!(saved.borrow().len(), writes + 1);
        assert_eq!(saved.borrow().last().map(|(_, d)| d.len()), Some(0));
        assert_eq!(panel.review.bar_view(), None);

        // Ctrl+Alt+M on the caret's line, with nothing selected, opens the editor there; in it
        // Shift+Enter adds a line, Enter saves.
        let view = panel.review.view_of("a.rs").expect("view");
        assert!(crate::testutil::pump_until(&ctx, 5, || view.is_mapped()));
        let buffer = view.buffer();
        let tail = buffer.iter_at_line(9).expect("tail");
        buffer.select_range(&tail, &tail);
        let ctrl_alt = gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::ALT_MASK;
        assert!(press(&view, gtk4::gdk::Key::m, ctrl_alt));
        let editor = open_popover(&view).expect("Ctrl+Alt+M opened the editor");
        let entry: gtk4::TextView =
            crate::testutil::find_first(editor.upcast_ref()).expect("entry");
        entry.buffer().set_text("Tail");
        assert!(!press(
            &entry,
            gtk4::gdk::Key::Return,
            gtk4::gdk::ModifierType::SHIFT_MASK
        ));
        assert!(
            panel.review.drafts().is_empty(),
            "Shift+Enter does not save"
        );
        assert!(press(
            &entry,
            gtk4::gdk::Key::Return,
            gtk4::gdk::ModifierType::empty()
        ));
        assert_eq!(panel.review.drafts().len(), 1);
        assert_eq!(panel.review.drafts()[0].note, "Tail");
        assert_eq!(panel.review.drafts()[0].start_line, 15);

        // Discard: one comment goes without asking.
        let discard = crate::testutil::find_by_class::<gtk4::Button>(
            panel.content.upcast_ref(),
            "diff-discard-review",
        )
        .expect("Discard");
        discard.emit_clicked();
        assert!(panel.review.drafts().is_empty());
        assert!(window.visible_dialog().is_none());

        // Two or more: it asks, and Cancel keeps them.
        for (from, to) in [(5, 6), (8, 9)] {
            buffer.select_range(&line_of(&buffer, from), &line_of(&buffer, to));
            let editor = panel.review.comment_on("a.rs").expect("the editor");
            save_note(&editor, "n");
        }
        assert_eq!(panel.review.drafts().len(), 2);
        discard.emit_clicked();
        let alert = window
            .visible_dialog()
            .and_downcast::<adw::AlertDialog>()
            .expect("Discard asks first");
        let answered = Rc::new(RefCell::new(None::<String>));
        let seen = Rc::clone(&answered);
        alert.connect_response(None, move |_, response| {
            *seen.borrow_mut() = Some(response.to_owned());
        });
        // Closing it (Escape, a press outside) answers its close response, Cancel. The answer is
        // what proves it: the window's visible dialog only clears once the closing animation has
        // run, after the answer.
        let first = alert.clone().upcast::<adw::Dialog>();
        assert!(crate::testutil::pump_until_dialog_open(&ctx, &first, 5));
        assert!(alert.close());
        assert!(crate::testutil::pump_until(&ctx, 5, || answered
            .borrow()
            .is_some()));
        assert_eq!(answered.borrow().as_deref(), Some("cancel"));
        assert_eq!(panel.review.drafts().len(), 2, "Cancel keeps the comments");
        discard.emit_clicked();
        let dialog = window
            .visible_dialog()
            .filter(|d| *d != first)
            .expect("asked again, with a new alert");
        assert!(crate::testutil::pump_until_dialog_open(&ctx, &dialog, 5));
        dialog.emit_by_name::<()>("response", &[&"discard"]);
        assert!(panel.review.drafts().is_empty());
        dialog.force_close();
        window.close();
    }

    /// The popover open on `view`'s file box, if any.
    fn open_popover(view: &gtk4::TextView) -> Option<gtk4::Popover> {
        let column = view.parent()?;
        crate::testutil::find_all::<gtk4::Popover>(&column)
            .into_iter()
            .find(|p| p.is_visible())
    }

    /// The start of line `n` of `buffer`.
    fn line_of(buffer: &gtk4::TextBuffer, n: i32) -> gtk4::TextIter {
        buffer.iter_at_line(n).expect("line")
    }

    /// Delivers a key press to the review's own key controller on `widget`; whether it was
    /// handled.
    fn press(
        widget: &impl IsA<gtk4::Widget>,
        key: gtk4::gdk::Key,
        state: gtk4::gdk::ModifierType,
    ) -> bool {
        use gtk4::glib::translate::IntoGlib;
        let controllers = widget.observe_controllers();
        let keys = (0..controllers.n_items())
            .filter_map(|i| {
                controllers
                    .item(i)
                    .and_downcast::<gtk4::EventControllerKey>()
            })
            .find(|k| k.name().as_deref() == Some(review::KEYS_NAME))
            .expect("the review's key controller");
        keys.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &0u32, &state])
    }

    /// A panel bound to `thread`, in a shown window, with `a.rs` expanded and on screen, whose
    /// writes and sends are logged.
    struct Rig {
        window: adw::Window,
        panel: DiffPanel,
        saved: Rc<RefCell<Vec<Vec<agent_kit::store::ReviewDraft>>>>,
        sent: Rc<RefCell<Vec<String>>>,
    }

    /// GTK. A review `send` refuses (a thread with no session yet) is kept whole, saved as it
    /// was, and the bar says why.
    pub(crate) fn a_refused_review_is_kept(send: impl Fn(String) -> Result<(), String> + 'static) {
        let rig = Rig::new("t1", one_file("a.rs", 10, "new one"));
        rig.panel.restore_review("t1", Vec::new());
        let why = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&why);
        rig.panel.connect_send_review(move |text| {
            let answer = send(text);
            *seen.borrow_mut() = answer.clone().err();
            answer
        });
        rig.comment(5, 5, "Kept");
        let writes = rig.saved.borrow().len();
        rig.panel.review.send_now();
        let why = why.borrow().clone().expect("the send was refused");
        assert_eq!(rig.panel.review.drafts().len(), 1, "nothing is lost");
        assert_eq!(rig.saved.borrow().len(), writes, "and nothing is written");
        assert_eq!(
            rig.panel.review.bar_view().map(|v| v.0),
            Some(format!("1 comment · Could not send the review: {why}"))
        );
        rig.window.close();
    }

    impl Rig {
        fn new(thread: &str, diff: Result<DiffOutcome, String>) -> Self {
            let ctx = glib::MainContext::default();
            let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
            let window = adw::Window::builder()
                .default_width(700)
                .default_height(700)
                .content(&panel.root)
                .build();
            panel.set_shown(true);
            window.present();
            let saved: Rc<RefCell<Vec<Vec<agent_kit::store::ReviewDraft>>>> = Rc::default();
            let log = Rc::clone(&saved);
            panel.connect_review_persist(move |_, drafts| log.borrow_mut().push(drafts));
            let sent: Rc<RefCell<Vec<String>>> = Rc::default();
            let log = Rc::clone(&sent);
            panel.connect_send_review(move |text| {
                log.borrow_mut().push(text);
                Ok(())
            });
            assert!(panel.bind_review(thread));
            let generation = panel.begin();
            panel.show(generation, diff);
            panel.file_expanders()[0].set_expanded(true);
            let view = panel.review.view_of("a.rs").expect("view");
            assert!(crate::testutil::pump_until(&ctx, 5, || view.is_mapped()));
            Self {
                window,
                panel,
                saved,
                sent,
            }
        }

        /// Comments on rows `from..=to` of `a.rs` with `note`.
        fn comment(&self, from: i32, to: i32, note: &str) {
            let view = self.panel.review.view_of("a.rs").expect("view");
            let buffer = view.buffer();
            let end = buffer
                .iter_at_line(to + 1)
                .unwrap_or_else(|| buffer.end_iter());
            buffer.select_range(&line_of(&buffer, from), &end);
            let editor = self.panel.review.comment_on("a.rs").expect("the editor");
            save_note(&editor, note);
        }
    }

    /// GTK: run from the window's construction test. A comment's Edit and Delete; a comment on a
    /// file not in the diff is listed in the bar with its own Delete; comments past the message
    /// budget stay, and the bar says so; comments made before the stored ones arrive are kept
    /// with them; after a failed read nothing is written, and the bar keeps saying so.
    pub(crate) fn review_rows_budget_and_loading() {
        let ctx = glib::MainContext::default();

        // Edit and Delete under the file's diff.
        let rig = Rig::new("t1", one_file("a.rs", 10, "new one"));
        rig.panel.restore_review("t1", Vec::new());
        rig.comment(5, 5, "First");
        rig.comment(9, 9, "Second");
        let content = rig.panel.content.clone().upcast::<gtk4::Widget>();
        let edit = crate::testutil::find_by_class::<gtk4::Button>(&content, "diff-comment-edit")
            .expect("Edit");
        edit.emit_clicked();
        let column = rig
            .panel
            .review
            .view_of("a.rs")
            .and_then(|v| v.parent())
            .expect("the file's box");
        let editor = crate::testutil::find_all::<gtk4::Popover>(&column)
            .into_iter()
            .find(|p| p.is_visible())
            .expect("the editor");
        let entry: gtk4::TextView =
            crate::testutil::find_first(editor.upcast_ref()).expect("entry");
        let shown = entry.buffer();
        assert_eq!(
            shown.text(&shown.start_iter(), &shown.end_iter(), false),
            "First",
            "the editor starts from the note"
        );
        save_note(&editor, "First, edited");
        let notes: Vec<String> = rig
            .panel
            .review
            .drafts()
            .into_iter()
            .map(|d| d.note)
            .collect();
        assert_eq!(notes, ["First, edited", "Second"]);
        assert_eq!(
            rig.saved.borrow().last().map(|d| d[0].note.clone()),
            Some("First, edited".to_owned())
        );
        crate::testutil::find_by_class::<gtk4::Button>(&content, "diff-comment-delete")
            .expect("Delete")
            .emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 5, || rig
            .panel
            .review
            .drafts()
            .len()
            == 1));
        assert_eq!(rig.panel.review.drafts()[0].note, "Second");

        // A diff without a.rs: its comment is listed in the bar, with its own Delete.
        let generation = rig.panel.begin();
        rig.panel.show(generation, one_file("b.rs", 1, "x"));
        let orphan = crate::testutil::find_by_class::<gtk4::Box>(&content, "diff-review-bar")
            .expect("the bar");
        let texts = crate::testutil::label_texts(orphan.upcast_ref());
        assert!(
            texts
                .iter()
                .any(|t| t == "a.rs · Line 12 · not in this diff"),
            "{texts:?}"
        );
        crate::testutil::find_by_class::<gtk4::Button>(orphan.upcast_ref(), "diff-comment-delete")
            .expect("its Delete")
            .emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 5, || rig
            .panel
            .review
            .drafts()
            .is_empty()));
        assert_eq!(rig.saved.borrow().last().map(Vec::len), Some(0));
        rig.window.close();

        // Past the budget: what fits goes, the rest stays, and the bar says so.
        let rig = Rig::new("t2", one_file("a.rs", 10, "new one"));
        rig.panel.restore_review("t2", Vec::new());
        let long = "n".repeat(agent_core::review::NOTE_MAX_BYTES);
        for _ in 0..5 {
            rig.comment(5, 5, &long);
        }
        rig.panel.review.send_now();
        let text = rig.sent.borrow().last().cloned().expect("sent");
        assert!(text.len() <= agent_core::review::REVIEW_BUDGET);
        let left = rig.panel.review.drafts().len();
        assert!(left > 0 && left < 5, "{left} left");
        let (words, _) = rig.panel.review.bar_view().expect("the bar stays");
        assert!(
            words.contains(&format!(
                "did not fit in one message and {}",
                if left == 1 { "is" } else { "are" }
            )),
            "{words}"
        );
        assert!(text.starts_with(&format!("Review comments on your changes ({}).", 5 - left)));
        rig.window.close();

        // Made before the stored ones arrive: nothing is written until they do, then both.
        let rig = Rig::new("t3", one_file("a.rs", 10, "new one"));
        rig.comment(5, 5, "Early");
        assert!(
            rig.saved.borrow().is_empty(),
            "nothing written before the read"
        );
        let stored = agent_kit::store::ReviewDraft {
            path: "a.rs".into(),
            side: crate::diff::Side::New,
            start_line: 12,
            end_line: 12,
            quoted: vec![" tail".into()],
            note: "Stored".into(),
            diff_base: "uncommitted".into(),
            created_at: 1,
        };
        rig.panel.restore_review("t3", vec![stored]);
        let written: Vec<String> = rig
            .saved
            .borrow()
            .last()
            .expect("the merged list is written")
            .iter()
            .map(|d| d.note.clone())
            .collect();
        assert_eq!(written, ["Early", "Stored"]);
        rig.window.close();

        // The read failed: comments are kept here, never written, and the bar keeps saying so.
        let rig = Rig::new("t4", one_file("a.rs", 10, "new one"));
        rig.panel.review_load_failed("t4");
        assert_eq!(
            rig.panel.review.bar_view().map(|v| v.0),
            Some(review::LOAD_FAILED.to_owned())
        );
        rig.comment(5, 5, "Unsaved");
        assert!(rig.saved.borrow().is_empty());
        assert_eq!(
            rig.panel.review.bar_view().map(|v| v.0),
            Some(format!("1 comment · {}", review::LOAD_FAILED))
        );
        rig.panel.restore_review("t4", Vec::new());
        assert!(rig.saved.borrow().is_empty(), "a late read is not taken");
        rig.window.close();
    }

    /// GTK: run from the window's construction test. The panel pops out into its own window,
    /// keeps its place (hidden) beside the thread, and comes back shown; the PR bar follows the
    /// branch and hands the clicked state over.
    pub(crate) fn the_panel_pops_out_docks_and_offers_a_pr(parent: &gtk4::Window) {
        let panel = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        let split = adw::OverlaySplitView::new();
        panel.attach(&split);
        panel.set_shown(true);
        assert!(panel.is_beside() && split.shows_sidebar());

        panel.pop_out(parent, "My thread");
        assert!(panel.is_detached());
        assert!(panel.is_shown());
        assert!(
            !split.shows_sidebar() && !panel.is_beside(),
            "the place beside the thread is hidden"
        );
        // Shown again by the split view itself (as it does when it stops overlaying): hidden
        // again while the panel is out.
        split.set_show_sidebar(true);
        crate::testutil::settle(&glib::MainContext::default());
        assert!(
            !split.shows_sidebar(),
            "no empty place beside the thread while popped out"
        );
        assert!(
            panel.changes_page.first_child().is_none(),
            "and its Changes page empty"
        );
        let window = panel
            .content
            .root()
            .and_downcast::<adw::Window>()
            .expect("the content is in its own window");
        assert_eq!(window.title().as_deref(), Some("Changes — My thread"));
        panel.pop_out(parent, "again");
        assert_eq!(
            panel.content.root().and_downcast::<adw::Window>(),
            Some(window.clone()),
            "a second pop-out brings the same window up"
        );

        // Closing the window docks the panel back, shown.
        window.close();
        assert!(!panel.is_detached());
        assert!(panel.is_beside() && split.shows_sidebar());
        assert_eq!(
            panel.changes_page.first_child().as_ref(),
            Some(panel.content.upcast_ref::<gtk4::Widget>())
        );
        panel.pop_out(parent, "My thread");
        panel.dock();
        assert!(!panel.is_detached());

        let clicked = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&clicked);
        panel.connect_open_pr(move |state| *seen.borrow_mut() = Some(state));
        let generation = panel.begin();
        panel.show_pr(
            generation,
            Some(Ok(PrOutcome::Ready(state(PushState::Ahead(2))))),
        );
        assert_eq!(
            panel.pr_view(),
            Some((
                "feat/x → master · 2 commits to push".to_owned(),
                "Push & Open PR".to_owned(),
                true
            ))
        );
        panel.pr_button.emit_clicked();
        assert_eq!(
            clicked.borrow().as_ref().map(|s| s.push.clone()),
            Some(PushState::Ahead(2))
        );
        // The push in flight: the button spins and cannot be pressed twice; the refresh after
        // it draws the bar afresh.
        panel.set_pushing(true);
        assert!(panel.is_pushing());
        assert_eq!(panel.pr_view().map(|v| v.2), Some(false));
        // A refresh landing mid-push (a turn ending, say) leaves it busy: no second push.
        panel.show_pr(
            generation,
            Some(Ok(PrOutcome::Ready(state(PushState::UpToDate)))),
        );
        assert!(panel.is_pushing());
        assert_eq!(panel.pr_view().map(|v| v.2), Some(false));
        // Its end gives the button back as that refresh left it.
        panel.set_pushing(false);
        assert!(!panel.is_pushing());
        assert_eq!(panel.pr_view().map(|v| v.2), Some(true));
        // A stale refresh changes nothing; no repository hides the bar.
        panel.show_pr(generation.wrapping_sub(1), None);
        assert!(panel.pr_view().is_some());
        panel.show_pr(generation, None);
        assert!(panel.pr_view().is_none());
        let generation = panel.begin();
        panel.show_pr(generation, Some(Err("boom".into())));
        assert_eq!(panel.pr_view().map(|v| v.2), Some(false));
    }

    /// GTK: run from the window's construction test. Comments made on the thread's file-change
    /// cards join the panel's one review; "Send Review" first looks for each new-side comment in
    /// its working file, off the main thread, the button spinning and nothing sent meanwhile,
    /// and the one message then names lines found, moved, gone, or not checked (a file outside
    /// the thread's folder, through a link that leads out), never a removed line's. A comment
    /// deleted while the files are checked is not sent.
    pub(crate) fn card_comments_join_the_review_and_are_checked_when_sent() {
        use crate::diff::{CommentSpan, Side};
        use agent_core::review::{Checked, Unchecked};
        let ctx = glib::MainContext::default();
        let span = |side: Side, start: u32, quoted: &[&str]| CommentSpan {
            side,
            start,
            end: start + quoted.len() as u32 - 1,
            rows: (0, 0),
            quoted: quoted.iter().map(|s| (*s).to_owned()).collect(),
        };

        // A panel with no thread takes no card comment.
        let unbound = DiffPanel::new(&crate::theme::Theme::diff_colours(Default::default()));
        assert_eq!(
            unbound.add_card_comment("a.rs", &span(Side::New, 1, &["+x"]), "n"),
            None
        );

        // The working files: the thread's folder `sub` in the repository, a file beside it.
        let tmp = tempfile::tempdir().expect("tmp");
        let top = tmp.path().join("repo");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).expect("dirs");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("dirs");
        std::fs::write(sub.join("a.rs"), "one\ntwo\nthree\n").expect("write");
        std::fs::write(sub.join("b.rs"), "inserted\nalpha\nbeta\n").expect("write");
        std::fs::write(elsewhere.join("c.rs"), "x\n").expect("write");
        std::os::unix::fs::symlink(elsewhere.join("c.rs"), sub.join("c.rs")).expect("link");
        let (top, sub) = (
            top.canonicalize().expect("canon"),
            sub.canonicalize().expect("canon"),
        );

        let rig = Rig::new("t1", one_file("a.rs", 10, "new one"));
        rig.panel.restore_review("t1", Vec::new());
        let add = |path: &str, span: CommentSpan, note: &str| {
            rig.panel.add_card_comment(path, &span, note)
        };
        assert_eq!(
            add("sub/a.rs", span(Side::New, 2, &[" two", "+three"]), "Here"),
            Some(1)
        );
        assert_eq!(
            add(
                "sub/b.rs",
                span(Side::New, 1, &["+alpha", "+beta"]),
                "Moved"
            ),
            Some(2)
        );
        assert_eq!(
            add("sub/gone.rs", span(Side::New, 1, &["+x"]), "Gone"),
            Some(3)
        );
        assert_eq!(add("sub/c.rs", span(Side::New, 1, &["+x"]), "Out"), Some(4));
        assert_eq!(
            add("sub/a.rs", span(Side::Old, 7, &["-removed"]), "Removed"),
            Some(5)
        );
        let drafts = rig.panel.review.drafts();
        assert!(drafts
            .iter()
            .all(|d| d.diff_base == agent_core::review::CARD_BASE));
        assert_eq!(
            rig.saved.borrow().last().map(Vec::len),
            Some(5),
            "card comments are saved with the rest"
        );
        assert!(rig
            .panel
            .review
            .bar_view()
            .is_some_and(|(words, on)| words.starts_with("5 comments") && on));

        // The check is held until answered: the button spins, and nothing is sent meanwhile.
        type Pending = Option<(Vec<agent_kit::review_check::CheckAsk>, review::CheckDone)>;
        let pending: Rc<RefCell<Pending>> = Rc::default();
        let asked = Rc::clone(&pending);
        rig.panel
            .connect_review_check(move |asks, done| *asked.borrow_mut() = Some((asks, done)));
        let content = rig.panel.content.clone().upcast::<gtk4::Widget>();
        let send = crate::testutil::find_by_class::<gtk4::Button>(&content, "diff-send-review")
            .expect("Send Review");
        send.emit_clicked();
        assert!(rig.panel.review.is_checking());
        assert!(!send.is_sensitive());
        assert!(rig.sent.borrow().is_empty());
        send.emit_clicked();
        let (asks, done) = pending.borrow_mut().take().expect("one check asked");
        assert_eq!(
            asks.iter().map(|a| a.path.as_str()).collect::<Vec<_>>(),
            ["sub/a.rs", "sub/b.rs", "sub/c.rs", "sub/gone.rs"],
            "every new-side comment, never a removed line"
        );

        // The real check, off the main thread.
        let (folder, root) = (sub, top);
        ctx.spawn_local(async move {
            let found = gtk4::gio::spawn_blocking(move || {
                agent_kit::review_check::check(&folder, Some(&root), &asks)
            })
            .await
            .unwrap_or_default();
            done(found);
        });
        assert!(crate::testutil::pump_until(&ctx, 5, || !rig
            .sent
            .borrow()
            .is_empty()));
        let text = rig.sent.borrow()[0].clone();
        for place in [
            "sub/a.rs, lines 2-3 (new side)\n",
            "sub/a.rs, no longer at these lines (was line 7, old side, removed)\n",
            "sub/b.rs, lines 2-3 (new side; at lines 1-2 when the comment was made)\n",
            &format!(
                "sub/c.rs, line 1 (new side; not checked against the file: {})\n",
                Unchecked::Outside.words()
            ),
            "sub/gone.rs, no longer in the file (was line 1, new side)\n",
        ] {
            assert!(text.contains(place), "{place:?} in {text}");
        }
        assert!(text.starts_with("Review comments on your changes (5)."));
        assert!(!rig.panel.review.is_checking());
        assert!(rig.panel.review.drafts().is_empty());
        assert_eq!(
            rig.panel.review.bar_view().map(|v| v.0),
            Some("Checked against the files: 1 moved, 1 no longer there, 1 not checked".into())
        );

        // Deleted while its file is checked: not sent.
        add("sub/a.rs", span(Side::New, 2, &[" two", "+three"]), "Late");
        send.emit_clicked();
        let (_, done) = pending.borrow_mut().take().expect("asked");
        rig.panel.review.clear();
        done(vec![Checked::Exact]);
        assert_eq!(rig.sent.borrow().len(), 1);

        // Added while its file is checked (even sorting earlier): not sent unchecked, and stays
        // for the next review.
        add(
            "sub/b.rs",
            span(Side::New, 1, &["+alpha", "+beta"]),
            "First",
        );
        send.emit_clicked();
        let (_, done) = pending.borrow_mut().take().expect("asked");
        add(
            "sub/a.rs",
            span(Side::New, 2, &[" two", "+three"]),
            "WhileChecking",
        );
        done(vec![Checked::Moved { start: 2, end: 3 }]);
        assert_eq!(rig.sent.borrow().len(), 2);
        let second = rig.sent.borrow()[1].clone();
        assert!(second.contains("sub/b.rs"), "{second}");
        assert!(!second.contains("WhileChecking"), "{second}");
        let kept = rig.panel.review.drafts();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "sub/a.rs");
        assert_eq!(kept[0].note, "WhileChecking");
        assert_eq!(
            rig.panel.review.bar_view().map(|v| v.0),
            Some("1 comment · 1 not in this diff · Checked against the files: 1 moved".into())
        );

        // A panel refresh landing while files are checked cannot shift the lines that were asked
        // about out from under the reply.
        rig.panel.review.clear();
        let generation = rig.panel.begin();
        rig.panel.show(generation, one_file("a.rs", 10, "new one"));
        rig.panel.file_expanders()[0].set_expanded(true);
        let view = rig.panel.review.view_of("a.rs").expect("view");
        assert!(crate::testutil::pump_until(&ctx, 5, || view.is_mapped()));
        rig.comment(5, 5, "BeforeRefresh");
        send.emit_clicked();
        let (asks, done) = pending.borrow_mut().take().expect("asked");
        assert!(!asks[0].from_card);
        let generation = rig.panel.begin();
        rig.panel.show(generation, one_file("b.rs", 1, "x"));
        done(vec![Checked::Exact]);
        assert_eq!(rig.sent.borrow().len(), 3);
        let third = &rig.sent.borrow()[2];
        assert!(third.contains("a.rs, line 10 (new side)\n"), "{third}");
        assert!(third.contains("BeforeRefresh"), "{third}");

        rig.window.close();
    }
}

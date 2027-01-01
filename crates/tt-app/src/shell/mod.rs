//! The window: nav bar, chat list, settings, queue, log.
//!
//! The panels live in the submodules beside this one. They are child modules
//! rather than siblings on purpose — a child can see this struct's private
//! fields, so splitting the file costs no encapsulation, whereas a sibling
//! module would have forced every piece of shell state to `pub(crate)`.
//!
//! **The one rule this file exists to hold: a worker event repaints the
//! window.** Under GPUI that meant scheduling a task to *await* the channel,
//! because a poll inside `render` only ran once something else had already
//! caused a frame — which the user experienced as moving the mouse to make the
//! app work. An immediate-mode window has no await to schedule: [`Shell::update`]
//! drains the bridge at the top of every frame, and what makes that correct is
//! that `bridge::Events` calls `request_repaint` on every send, so the frame it
//! drains in is one a worker asked for. **Nothing in this crate may send an
//! event by any route that does not wake the context.**

mod analysis;
mod catchup;
mod chats;
mod chrome;
mod commands;
mod events;
mod keys;
mod people;
mod queue;
mod settings;
mod signin;
mod summaries;
mod viewer;

pub(crate) use chrome::RAIL_WIDTH;

use crate::bridge::{Activity, Bridge, Event};
use crate::journal::Journal;
use crate::list::{self, Category, SortMode};
use crate::login::{LoginDialog, Stage};
use crate::pending::Pending;
use crate::queue::Queue;
use crate::settings_form::SettingsForm;
use eframe::egui::{self, Context};
use tgx_tg::cancel::Cancel;
use tgx_tg::client::ChatInfo;
use tgx_tg::config::Settings;
use tgx_ui::tokens::Palette;

/// What the body of the window is showing.
///
/// **The window has one job at a time, and this says which.**
///
/// Four regions used to be on screen permanently: the chat list, the settings,
/// the queue and the log. That is two different tasks shown at once and both
/// starved. Before a run the chat list *is* the work — six hundred rows, a
/// filter, a sort, a selection worth several thousand messages. During one the
/// queue and the log are the work and the list is irrelevant. Settings are
/// consulted rarely and changed rarely, and they are twenty-five controls.
///
/// Sharing one 400pt column between the three left the queue's Chat column —
/// the only cell that says which row is which — with about 110 points, the
/// settings in a scrolling tube that showed four rows of twenty-five, and the
/// log in 160. Every one of those is fixed by the same move: show one, full
/// width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    /// Pick what to export. The default, and where a session starts.
    #[default]
    Chats,
    /// Where it goes and what it contains.
    Settings,
    /// The queue: what a run has to do, what it is doing, and the log.
    ///
    /// **Named for the thing, not for the activity.** It was `Run`, and the
    /// panel inside it has always been headed QUEUE — so the tab and the thing
    /// it opened had two different names, and the one the user could act on
    /// (rows they can add to and take out of) was the one that was not on the
    /// tab.
    Queue,
    /// Read what the databases hold: one chat at a time, deleted and edited
    /// messages marked, every earlier version, a search.
    ///
    /// **Not on the rail: a place you go into from Analysis**, by a row's
    /// Read, with a way back. It was a fourth tab with a database picker of
    /// its own, which made two listings of the same files. It needs no
    /// sign-in and no connection.
    Viewer,
    /// Every export on disk, and a report for each: what was the analyser's
    /// whole window, and now also the way into the Viewer. See [`analysis`].
    Analysis,
    /// What happened in a chat between two days, written by the local model.
    /// See [`summaries`].
    Summaries,
}

impl View {
    /// The rail, in order. The Viewer is reached through Analysis, or
    /// through a summary's citation.
    pub const ALL: [View; 5] = [
        View::Chats,
        View::Queue,
        View::Analysis,
        View::Summaries,
        View::Settings,
    ];

    /// Which rail entry is lit while this view shows: the Viewer's is the
    /// Analysis's, because that is where it was opened from and where its back
    /// link goes.
    pub fn on_rail(self) -> View {
        match self {
            View::Viewer => View::Analysis,
            v => v,
        }
    }

    /// The word on the rail and the top bar (TELEGRAMTOOLS.md §4.4). The
    /// enum keeps its old names; what a person reads is Activity, because the
    /// view now holds report runs as well as the export queue, and the reader
    /// is a verb on an Analysis row rather than a place of its own.
    pub fn label(self) -> &'static str {
        match self {
            View::Chats => "Chats",
            View::Settings => "Settings",
            View::Queue => "Activity",
            View::Viewer => "Read",
            View::Analysis => "Analysis",
            View::Summaries => "Summaries",
        }
    }
}

/// One row as the list paints it.
///
/// Owned, not borrowed, because it is a **cache**: the list is virtualised and
/// asks for its visible range on every frame, and re-filtering and re-sorting
/// the whole account inside that callback is work done sixty times a second for
/// an answer that changed once. Rebuilt by [`Shell::rebuild_rows`] when the
/// chats, the filter, the sort, the grouping or a fold changes — and nowhere
/// else.
pub enum PaintedRow {
    Heading {
        category: Category,
        total: usize,
        folded: bool,
    },
    Chat(ChatInfo),
}

pub struct Shell {
    /// The tokio side. The UI thread never blocks on it.
    bridge: Bridge,

    palette: Palette,
    settings: Settings,
    /// The editable settings' text fields.
    ///
    /// Not an `Option` any more. Under GPUI these were `Entity<InputState>`,
    /// which cannot exist without a live `Window`, so the headless shell the
    /// interaction tests drive had to carry `None` and skip them. egui binds a
    /// field to a `&mut String`, so the buffer is ordinary data and the tests
    /// reach the same one the window does.
    form: SettingsForm,
    /// The filter box's buffer. **The one copy** — `view.filter` is written
    /// from it, never typed into separately, because a second copy of the same
    /// string is how the empty state ends up quoting something other than what
    /// is in the box.
    search: String,
    /// The saved-selection name field's buffer. See `Shell::saved_selections`.
    selection_name: String,
    /// Ctrl+F was pressed: the view's filter or search box takes the focus
    /// when next drawn. See [`Shell::shortcuts`].
    focus_filter: bool,

    signed_in: bool,
    /// Who is signed in, as Telegram names them — the rail's foot says it.
    /// `None` until a sign-in answers, and after none.
    account: Option<String>,
    /// Sign out has been pressed once; the next press does it. See
    /// [`Shell::sign_out`].
    sign_out_armed: bool,
    /// A sign-out is on the worker.
    signing_out: bool,
    /// Reset settings has been pressed once; the next press does it.
    reset_armed: bool,
    /// Settings' Advanced section is unfolded. Not kept between launches.
    advanced_open: bool,
    /// The stored zoom changed under the window — a reset — and the context
    /// has not been told. `track_window` would otherwise copy the old zoom
    /// straight back into the settings on the next frame.
    zoom_stale: bool,
    /// Tracked separately from `chats.is_empty()`: the list is empty both
    /// before a sign-in and after one that found nothing, and those two need
    /// opposite instructions.
    loaded: bool,
    exporting: bool,
    counting: bool,
    /// The ticked chats' people, from Telegram. Shown in place of the chat
    /// list while open; its counting runs under `counting`.
    people: people::People,
    /// Update databases is reading the destination. Short, but long enough on
    /// a network drive for a second press to start a second scan.
    scanning: bool,
    /// Check folder is looking; its button is off until it answers.
    checking: bool,
    /// Find duplicate media is reading every file in the destination — the
    /// slowest of the folder buttons, so the one a second press most hurts.
    deduping: bool,
    /// **The stop signal, shared with the worker.** Setting `exporting = false`
    /// and writing "Stopped" is not stopping: the export went on writing files
    /// and then overwrote the message with its own success. This is the flag
    /// the read loop actually reads.
    cancel: Cancel,

    chats: Vec<ChatInfo>,
    /// Ticks are held **by chat id**, so they survive re-sorting, regrouping
    /// and filtering.
    selected: std::collections::HashSet<i64>,
    /// How the list is filtered and sorted — and, in `view.disk`, what the
    /// destination already holds of each chat, which the marks, the presence
    /// filter and the size sort all read. That is refreshed when the list
    /// loads, when the destination changes and when a run ends; see
    /// [`Shell::scan_destination`].
    view: list::View,
    rows: Vec<PaintedRow>,
    /// Something changed what the rows would be. Rebuilt once at the end of an
    /// event batch rather than on every event that invalidates them.
    rows_stale: bool,
    /// How many chats the filter leaves, cached with the rows. **Not**
    /// `rows.len()`: a folded category hides its rows but its chats still count
    /// as visible, because folding is a way of looking at the list rather than
    /// a second filter.
    visible_count: usize,

    /// Which of the three the body is showing. See [`View`].
    ///
    /// **Named `body` and not `view`**, because `view: list::View` beside it is
    /// how the chat list is filtered and sorted, and two fields called `view`
    /// meaning different things in one struct is a bug waiting for a hurried
    /// afternoon.
    body: View,
    /// The user changed the view by hand, so a run must not change it back.
    ///
    /// Starting an export switches to Run once — that is where the answer to
    /// "what is it doing?" now lives, and leaving someone on the chat list
    /// watching nothing happen is the failure this avoids. But if they then go
    /// and look at Settings mid-run, the next `Progress` event must not yank
    /// them away again.
    body_pinned: bool,

    status: String,
    /// Why the run could not proceed, if something said so.
    ///
    /// Held only until the run ends, because a run that ends with a stated
    /// cause should say the cause and not just the tally — and the two arrive
    /// in the same event batch, so without this the tally simply wins.
    failure: Option<String>,
    journal: Journal,
    queue: Queue,
    /// The same run's work list, as the worker sees it.
    ///
    /// [`Queue`] above is what the table paints — one row per chat, including
    /// the ones that have already finished. This is what is *left to do*, and
    /// the export worker pops from it. Two structures because they answer two
    /// questions, and every writer touches both: `start_export` seeds them,
    /// the × on a row removes from both. See [`crate::pending`].
    pending: Pending,
    /// Chats counted so far, and how many there are. Separate from the export's
    /// progress because **one bar has two claimants** and the export owns it.
    count_progress: Option<(usize, usize)>,
    /// The export's clock and speed. See [`crate::pace`].
    pace: crate::pace::Pace,
    /// The media pass's speed, in bytes: a chat's files are not its messages,
    /// and the read's rate says nothing about how long they will take.
    file_pace: crate::pace::Pace,

    /// **One dialog, ever.** An `Option`, not a flag plus a stage, so
    /// "is one open?" and "which one?" cannot disagree.
    login: Option<LoginDialog>,

    /// Whether the log's Copy control has been used since the last line landed.
    ///
    /// Cleared by every new line, because the thing on the clipboard is then no
    /// longer the thing on screen, and a control still reading "Copied" over a
    /// log that has moved on is a claim that has quietly become false.
    log_copied: bool,
    /// A run has ended and the taskbar button should flash. A flag rather than
    /// a call because `apply` holds no context; `update` sends it and clears it.
    wants_attention: bool,
    /// What the run-finished notification says, waiting for `update` to send
    /// it — which it does only to a window that is not focused. See
    /// [`crate::notify`].
    notice: Option<String>,
    /// Which of the log's two Copy controls `log_copied` is about — the whole
    /// transcript or just the warnings — so only that one reads "Copied".
    copied_warnings: bool,
    /// When the scheduled sync next runs; `None` while it is off. Counted from
    /// launch and from the end of each run, so a long run never has a second
    /// one queued up behind it. See [`Shell::tick_schedule`].
    next_sync: Option<std::time::Instant>,
    /// Whether the startup work has been submitted. The bridge cannot wake a
    /// window that does not exist yet, so the two jobs `Shell::new` used to
    /// spawn are submitted on the first frame instead — see [`Shell::update`].
    started: bool,
    /// The palette changed and the context has not been told.
    ///
    /// The fonts go in once per context (`theme::install_fonts`), but the
    /// style is still cloned and replaced on every call, for an answer that
    /// changes when someone clicks the chip. Starts `true` so the first frame
    /// installs it.
    theme_stale: bool,
    /// Frames drawn. Only [`shot`] reads it, to know when the layout has
    /// settled enough to be worth photographing.
    frame_no: u32,
    /// The last frame something the screenshot should wait for was still
    /// loading; [`shot`] counts its settling frames from here.
    shot_busy_until: u32,
    /// The Viewer's state: which database is open, its rows, the selection,
    /// the search, and where its way back goes. See [`viewer`].
    viewer: viewer::ViewerState,
    /// The Analysis view's state: its folder, its rows, and the analyser run.
    /// See [`analysis::Analysis`].
    analysis: analysis::Analysis,
    /// The Summaries view's state, and the model server it started, if it
    /// did. See [`summaries`].
    summaries: summaries::SummariesState,
    /// The notification-area icon, while Close to the tray is on. Made on a
    /// frame, because it needs the window's handle. See [`crate::tray`].
    tray: Option<crate::tray::Tray>,
    /// The icon could not be added, so the X closes as it always did. Not
    /// tried again every frame; cleared when the setting goes off.
    tray_failed: bool,
    /// Quit was chosen from the icon's menu: the close that follows is a real
    /// one, not a trip to the tray.
    quitting: bool,
}

impl Shell {
    /// Build the shell from the settings `main` already read for the window's
    /// size and place.
    ///
    /// Takes no context: everything here is data. The startup work waits for
    /// the first frame, which is the first moment there is a window to wake.
    pub fn with(settings: Settings) -> Self {
        Self::with_settings(settings)
    }

    /// The same state without a window, for the interaction tests.
    ///
    /// **Defaults, not `Settings::load()`.** Loading reads the settings file
    /// beside the workspace root, so a test asserting on a fold or a sort mode
    /// would pass or fail according to what the developer last did in the app —
    /// a machine-specific failure with no hint of where it came from.
    #[cfg(test)]
    fn headless() -> Self {
        Self::with_settings(Settings::default())
    }

    fn with_settings(settings: Settings) -> Self {
        let palette = Palette::named(&settings.theme);
        // **Reported, not panicked.** This runs before `WINDOW_OPENED` is set,
        // so a panic here takes the hook's other branch and tells the user
        // their machine needs working graphics drivers — for a failure to spawn
        // two worker threads, which has nothing to do with the renderer and
        // would send them to fix a graphics card that is fine.
        // `report_startup_failure` is the path every other startup failure
        // already takes, and it reaches `startup-error.log`, which is the only
        // channel that survives a double-click.
        let bridge = match crate::bridge::Bridge::new() {
            Ok(b) => b,
            Err(e) => {
                crate::report_startup_failure(&format!(
                    "TelegramTools could not start its background worker: {e}\n\
                     Nothing that talks to Telegram can run without it. This is \
                     not a graphics problem."
                ));
                std::process::exit(1);
            }
        };
        let view = list::View {
            sort: SortMode::from_key(&settings.sort_mode),
            grouped: settings.group_by_type,
            // A name that matches no category is dropped rather than kept, so a
            // settings file from another build opens on a list that is merely
            // unfolded instead of one that will not load.
            folded: settings
                .folded_categories
                .iter()
                .filter_map(|name| Category::ALL.into_iter().find(|c| c.key() == name))
                .collect(),
            ..Default::default()
        };
        let next_sync = schedule_from(&settings, std::time::Instant::now());
        let mut summaries = summaries::SummariesState::default();
        summary_choices(&mut summaries, &settings);
        Self {
            summaries,
            next_sync,
            bridge,
            palette,
            form: SettingsForm::new(&settings),
            settings,
            search: String::new(),
            selection_name: String::new(),
            focus_filter: false,
            signed_in: false,
            loaded: false,
            exporting: false,
            counting: false,
            people: Default::default(),
            scanning: false,
            checking: false,
            deduping: false,
            cancel: Cancel::new(),
            chats: Vec::new(),
            selected: Default::default(),
            view,
            rows: Vec::new(),
            rows_stale: false,
            visible_count: 0,
            body: View::default(),
            body_pinned: false,
            status: "Not signed in".into(),
            failure: None,
            journal: Journal::default(),
            queue: Queue::default(),
            pending: Pending::new(),
            count_progress: None,
            pace: Default::default(),
            file_pace: Default::default(),
            login: None,
            log_copied: false,
            wants_attention: false,
            notice: None,
            copied_warnings: false,
            started: false,
            theme_stale: true,
            frame_no: 0,
            shot_busy_until: 0,
            viewer: viewer::ViewerState {
                // What a photograph of the Viewer is of. Nothing, unless
                // `TGX_SHOT` is set.
                inner: tgx_viewer::Viewer {
                    want_title: shot::database(),
                    want_media: shot::find(),
                    ..Default::default()
                },
                back: None,
            },
            analysis: Default::default(),
            account: None,
            sign_out_armed: false,
            signing_out: false,
            reset_armed: false,
            advanced_open: shot::advanced(),
            zoom_stale: false,
            tray: None,
            tray_failed: false,
            quitting: false,
        }
    }

    /// The work `Shell::new` used to submit, deferred to the first frame.
    ///
    /// It has to be: a sender handed out before `Bridge::wake_with` cannot
    /// repaint, and these two are the events that decide what the very first
    /// screen says.
    fn start_up(&mut self) {
        // Said once, where a warning is kept; Settings carries the way out.
        if let Some(why) = tgx_tg::config::settings_unreadable() {
            self.journal.warn(format!(
                "Your settings file was not used: {why}. Nothing is saved over it until \
                 you choose to in Settings."
            ));
        }
        let tx = self.bridge.sender();
        // The one caller `config::lockdown_error` was written for. Until it
        // existed nothing asked, and an ACL failure on the folder holding a
        // bearer credential reached only `log::warn!`.
        //
        // **Submitted, not called.** The Windows implementation shells out to
        // `icacls`, and this is on the path of building the window — a
        // subprocess on a slow or network volume would hold the first frame
        // with nothing on screen to say why.
        self.bridge.spawn(async move {
            crate::actions::report_data_dir_protection(&tx);
            // Where to find the transcript of everything that follows. In the
            // log panel because that is where someone already is when they
            // want it, and the panel's own lines stop at the screen.
            let _ = tx.send(crate::bridge::Event::Log(format!(
                "Logging to {}",
                tgx_tg::logging::log_file().display()
            )));
        });
        // A new build's viewer over the last one's, before anything is read.
        self.place_viewer();

        // **Chats on launch, when there is a session to load them with.**
        // Nothing used to connect until the user pressed 01, so a saved
        // sign-in bought nothing on startup: the window opened onto "Not
        // signed in" and an empty list, and the two presses that fixed it were
        // the same two presses every time. A signed-in probe answers
        // `SignedIn`, which loads the list — see `apply`.
        //
        // Gated on there being something to try with, so a fresh install does
        // not open onto a failure it could have predicted. Testing for the
        // session *file* rather than reading it: whether a credential exists
        // is not the credential.
        //
        // **Not under `TGX_SHOT`.** A photograph of the window is not
        // permission to use the account: the probe connects with the stored
        // session key, which CLAUDE.md says is not done without the account
        // holder asking. The list is fed a made-up account instead — see
        // [`shot::chats`] — so the Chats view still has rows to photograph.
        if shot::path().is_some() {
            self.signed_in = true;
            self.account = Some("Demo Account".into());
            self.apply(crate::bridge::Event::Chats(shot::chats()));
            return;
        }
        self.probe_session();
    }

    /// Sign in with the session on disk, if there is one to try. `false`
    /// when there is not.
    fn probe_session(&mut self) -> bool {
        let saved = self.settings.api_id != 0
            && !self.settings.api_hash.is_empty()
            && tgx_tg::config::session_file().exists();
        if saved {
            let tx = self.bridge.sender();
            let settings = self.settings.clone();
            self.bridge
                .spawn(async move { crate::actions::sign_in(settings, tx).await });
        }
        saved
    }

    /// The filter box's text became this. **One writer for the filter.**
    fn set_filter(&mut self, text: String) {
        if self.view.filter == text {
            return;
        }
        self.view.filter = text;
        // On the filter changing, and only then: a search opens what it found,
        // but the user may still fold a category while the search is running.
        // See `list::reopen_matched`.
        list::reopen_matched(&self.chats, &mut self.view);
        self.rebuild_rows();
    }

    // -- the one writer for a chat's count ---------------------------------

    /// Put a message count on a chat.
    ///
    /// **The only place that does.** Three sources reach here — the Count
    /// button, the total an export looks up for its progress bar, and the
    /// number an export actually wrote — and painting, sorting and the
    /// selection footer all read the value it sets. With more than one setter a
    /// finished export left the row showing one number and sorting on another.
    ///
    /// `None` is a legitimate argument and means *not counted*: it paints
    /// blank, sorts last, and is not zero.
    fn set_count(&mut self, chat_id: i64, count: Option<i64>) {
        if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
            chat.message_count = count;
        }
        // A count changes what "Most messages" sorts on, so the rows are stale
        // — but the rebuild waits for the end of the batch. See `update`.
        self.rows_stale = true;
    }

    fn count_of(&self, chat_id: i64) -> Option<i64> {
        self.chats
            .iter()
            .find(|c| c.id == chat_id)
            .and_then(|c| c.message_count)
    }

    /// Rebuild the rows if something has invalidated them.
    fn rebuild_rows_if_stale(&mut self) {
        if self.rows_stale {
            self.rebuild_rows();
        }
    }

    /// Recompute the painted rows. See [`PaintedRow`] for why they are cached.
    ///
    /// The visible *count* is cached with them, and for the same reason:
    /// `list::visible` sorts, and the empty state and the selection buttons
    /// both ask about it on every frame. Three sorts of the whole account per
    /// frame, sixty times a second, for a number that changes when the filter
    /// does.
    fn rebuild_rows(&mut self) {
        self.rows_stale = false;
        self.visible_count = list::visible(&self.chats, &self.view).len();
        self.rows = list::rows(&self.chats, &self.view)
            .into_iter()
            .map(|row| match row {
                list::Row::Heading {
                    category,
                    total,
                    folded,
                } => PaintedRow::Heading {
                    category,
                    total,
                    folded,
                },
                list::Row::Chat(chat) => PaintedRow::Chat(chat.clone()),
            })
            .collect();
    }

    /// The chats a filter leaves visible — what All / None / Invert act on.
    ///
    /// Sorts, so it is called from click handlers and not from painting. The
    /// two places that only need to know *how many* read the cached count.
    fn visible(&self) -> Vec<&ChatInfo> {
        list::visible(&self.chats, &self.view)
    }

    /// Show a view because the user asked for it. **Pins it.**
    pub(super) fn show(&mut self, body: View) {
        // A half-pressed Sign out or Reset does not survive going somewhere
        // else.
        self.sign_out_armed = false;
        self.reset_armed = false;
        // **The Viewer's way back lasts as long as the visit.** Left set, a
        // citation's `Summaries` outlived it: the next way into the Viewer —
        // Analysis's search — offered a way back to a view it did not come
        // from, and `summaries_idle` counted the reading as time in Summaries,
        // so the model server it started was never let go.
        if body != View::Viewer {
            self.viewer.back = None;
        }
        self.body = body;
        self.body_pinned = true;
    }

    /// An Analysis row's Read: open that chat in the Viewer and go there.
    ///
    /// Pinned like a rail click, because it is one — the user asked to be in
    /// the Viewer, and a run starting must not take them out of it.
    pub(super) fn read(&mut self, read: analysis::Read) {
        let db = tgx_viewer::data::Database::from(read);
        if !self.viewer.is_open(&db.path, db.chat_id) {
            self.viewer_open(db, None);
        }
        self.viewer.back = None;
        self.show(View::Viewer);
    }

    /// Show a view because something happened. Yields to a hand-made choice.
    ///
    /// The one caller is the start of an export: that is the moment the answer
    /// to "what is it doing?" moves to the Run view, and leaving someone on the
    /// chat list watching nothing happen is the whole reason this exists. It
    /// steps aside afterwards, so opening Settings mid-run is not undone by the
    /// next progress event.
    pub(super) fn suggest(&mut self, body: View) {
        if !self.body_pinned {
            self.body = body;
        }
    }

    /// With the appearance set to System, follow Windows' app mode — on
    /// launch and whenever it changes while the window is open.
    fn follow_system_theme(&mut self, ctx: &Context) {
        if self.settings.theme != "system" {
            return;
        }
        let wanted = system_palette(ctx.system_theme());
        if wanted != self.palette {
            self.palette = wanted;
            self.theme_stale = true;
        }
    }

    /// Note where the window is and how far it is zoomed, for `on_exit` to
    /// save. In logical points, which is what the next launch's builder
    /// takes — egui's own points are those divided by the zoom.
    fn track_window(&mut self, ctx: &Context) {
        let zoom = ctx.zoom_factor();
        if shot::path().is_some() {
            return;
        }
        self.settings.zoom = zoom;
        let (outer, inner, maximized, minimized) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized, v.minimized)
        });
        // Maximised or minimised is not a size to come back to: the restored
        // one stays as it was last seen. Nor is minimised a reason to forget
        // maximised — a window quit from the tray is always minimised.
        if minimized == Some(true) {
            return;
        }
        self.settings.window_maximized = maximized.unwrap_or(false);
        if maximized == Some(true) {
            return;
        }
        if let (Some(outer), Some(inner)) = (outer, inner) {
            self.settings.window = vec![
                outer.min.x * zoom,
                outer.min.y * zoom,
                inner.width() * zoom,
                inner.height() * zoom,
            ];
        }
    }

    /// Close to the tray, once a frame: the icon there while the setting is
    /// on and gone when it is off, a window raised some other way given its
    /// taskbar button back, and the menu's Quit turned into a real close.
    ///
    /// Never for a photograph, which touches nothing and closes itself.
    fn keep_tray(&mut self, ctx: &Context, frame: &eframe::Frame) {
        if !self.settings.close_to_tray || shot::path().is_some() {
            self.tray = None;
            self.tray_failed = false;
            return;
        }
        if self.tray.is_none() && !self.tray_failed {
            self.tray = crate::tray::Tray::new(frame, ctx);
            self.tray_failed = self.tray.is_none();
            if self.tray_failed {
                self.journal
                    .warn("Could not add the tray icon, so the X still quits.");
            }
        }
        let Some(tray) = &mut self.tray else {
            return;
        };
        tray.follow();
        if tray.quit_asked() {
            log::info!("quit from the tray");
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        tray.tip(if self.exporting {
            "TelegramTools — exporting"
        } else {
            crate::TITLE
        });
    }

    /// Settings › Viewer beside the databases: put TelegramViewer.exe in the
    /// destination, if the copy there is missing or older. Off the window's
    /// thread; says something only when it copied or could not.
    pub(super) fn place_viewer(&mut self) {
        if !self.settings.viewer_beside_databases
            || !self.settings.export_db
            || shot::path().is_some()
        {
            return;
        }
        let (tx, dir) = (self.bridge.sender(), self.settings.output_dir.clone());
        self.bridge
            .spawn(async move { crate::actions::viewer::place_in(dir, tx).await });
    }

    /// The X with Close to the tray on: minimised into the notification area,
    /// still running. `true` if that is where it went; `false` means close.
    fn close_to_tray(&mut self) -> bool {
        if self.quitting {
            return false;
        }
        let Some(tray) = &mut self.tray else {
            return false;
        };
        log::info!("closed to the tray");
        tray.hide();
        // What `on_exit` would save. A sign-out or shutdown ends a process in
        // the tray without reaching it.
        if shot::path().is_none() {
            if let Err(e) = self.settings.save() {
                log::warn!("could not save the window's place: {e}");
            }
        }
        true
    }

    fn list_state(&self) -> tgx_ui::components::ListState {
        tgx_ui::components::ListState::decide(
            self.signed_in,
            self.loaded,
            self.chats.len(),
            self.visible_count,
        )
    }

    /// **All / None / Invert act on the *visible* rows**, so over an empty list
    /// every one is a no-op — and a button that is enabled and does nothing
    /// teaches that the interface is unreliable.
    fn selection_actions_enabled(&self) -> bool {
        self.visible_count > 0
    }

    fn selection_total(&self) -> (i64, bool) {
        let mut total = 0i64;
        let mut any_uncounted = false;
        for c in self.chats.iter().filter(|c| self.selected.contains(&c.id)) {
            match c.message_count {
                Some(n) => total += n,
                // A missing count is not a count of zero.
                None => any_uncounted = true,
            }
        }
        (total, any_uncounted)
    }
}

/// Put the stored summary choices on the Summaries and Catch up forms: the last
/// summary's length and language, and the days. At launch, and after a reset.
fn summary_choices(summaries: &mut summaries::SummariesState, settings: &Settings) {
    summaries.length =
        tga_run::tga_sum::Length::parse(&settings.summary_length).unwrap_or_default();
    summaries.lang = tga_run::tga_sum::Lang::parse(&settings.summary_lang).unwrap_or_default();
    summaries.catchup.days = tga_run::catchup::Days::parse(&settings.catchup_days);
    summaries.from_last = settings.summary_from_last;
}

/// When the scheduled sync is next due, counted from `now`; `None` when the
/// interval is 0.
fn schedule_from(settings: &Settings, now: std::time::Instant) -> Option<std::time::Instant> {
    let hours = settings.sync_every_hours;
    (hours > 0).then(|| now + std::time::Duration::from_secs(u64::from(hours) * 3600))
}

/// Save a frame to disk and quit, for looking at the window without a person.
///
/// **Reading the screen from outside does not work on this window.** eframe
/// draws with OpenGL, and an unoccluded GL surface goes to the display without
/// passing through the desktop compositor — so `CopyFromScreen` returns black,
/// `PrintWindow` returns white, and the one capture that ever succeeded did so
/// because a browser happened to be sitting on top of it. Three passes over this
/// design were made without anyone seeing it, and a glyph that rendered as `?`
/// in every category heading survived all three.
///
/// `TGX_SHOT=<path>` asks egui for the frame it just drew and writes it there as
/// raw RGBA, prefixed with `TGXS`, the width and the height as little-endian
/// `u32`s. Raw because a PNG encoder is a dependency this app has no other use
/// for; `tools/shot.ps1` turns it into an image.
///
/// `TGX_SHOT_VIEW=chats|settings|advanced|queue|viewer|analysis|summaries` picks which view to draw
/// first, `TGX_SHOT_DB=<part of a title>` which database the viewer opens, and
/// `TGX_SHOT_ANALYSIS=<folder>` which folder Analysis lists — never the
/// real destination, which is other people's chat titles.
///
/// Nothing here runs unless the variable is set, and it is read once.
mod shot {
    use super::*;

    /// Frames to let the layout settle before asking. The first frame installs
    /// fonts and the style; asking on it captures the frame before the design.
    const SETTLE: u32 = 3;

    pub(super) fn path() -> Option<String> {
        std::env::var("TGX_SHOT").ok().filter(|s| !s.is_empty())
    }

    pub(super) fn database() -> Option<String> {
        std::env::var("TGX_SHOT_DB")
            .ok()
            .filter(|s| !s.is_empty() && path().is_some())
            .map(|s| s.to_lowercase())
    }

    pub(super) fn analysis() -> Option<String> {
        std::env::var("TGX_SHOT_ANALYSIS")
            .ok()
            .filter(|s| !s.is_empty() && path().is_some())
    }

    /// `TGX_SHOT_FIND=<label>`: once the database loads, bring the first
    /// message whose media label contains it (`photo`, `sticker`, `poll`…)
    /// into view — so the picture is of the thing being checked.
    pub(super) fn find() -> Option<String> {
        std::env::var("TGX_SHOT_FIND")
            .ok()
            .filter(|s| !s.is_empty() && path().is_some())
            .map(|s| s.to_lowercase())
    }

    /// The account a photograph shows: invented, every kind and state the
    /// list paints, and nobody's real chats — a shot is something that gets
    /// pasted into an issue.
    pub(super) fn chats() -> Vec<ChatInfo> {
        use tgx_tg::client::ChatKind::*;
        let now = chrono::Local::now().timestamp();
        let hour = 3600;
        [
            ("Design review", Supergroup, true, Some(48_210), 2 * hour),
            ("Field notes", Supergroup, true, Some(8_206), 5 * hour),
            ("Book club", Group, false, Some(1_342), 26 * hour),
            (
                "Release announcements",
                Channel,
                false,
                Some(612),
                3 * 24 * hour,
            ),
            ("Ana Petrović", Private, false, Some(3_904), 40 * 60),
            ("Marko", Private, false, None, 9 * 24 * hour),
            ("Weather bot", Bot, false, Some(88), 30 * 24 * hour),
            ("Old planning group", Group, false, None, 200 * 24 * hour),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (title, kind, is_forum, count, ago))| ChatInfo {
            id: 1_000 + i as i64,
            title: title.into(),
            kind,
            last_activity: now - ago,
            is_forum,
            public: false,
            message_count: count,
            migration: None,
        })
        .collect()
    }

    pub(super) fn view() -> Option<View> {
        match std::env::var("TGX_SHOT_VIEW").ok()?.as_str() {
            "chats" => Some(View::Chats),
            "settings" | "advanced" => Some(View::Settings),
            "queue" | "activity" => Some(View::Queue),
            "viewer" => Some(View::Viewer),
            "analysis" => Some(View::Analysis),
            "summaries" | "onechat" => Some(View::Summaries),
            _ => None,
        }
    }

    /// Settings with Advanced unfolded.
    pub(super) fn advanced() -> bool {
        path().is_some() && std::env::var("TGX_SHOT_VIEW").is_ok_and(|v| v == "advanced")
    }

    /// Summaries on its One chat page rather than Catch up.
    pub(super) fn one_chat() -> bool {
        std::env::var("TGX_SHOT_VIEW").is_ok_and(|v| v == "onechat")
    }

    /// Ask on the settling frame, write on the frame the answer arrives.
    pub(super) fn tick(ctx: &Context, frame_no: u32, to: &str) {
        if frame_no == SETTLE {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        let shot = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        let Some(image) = shot else {
            // Keep frames coming: egui repaints on demand, and a window nobody
            // is touching would otherwise sit still and never reach `SETTLE`.
            ctx.request_repaint();
            return;
        };
        let [w, h] = [image.width() as u32, image.height() as u32];
        let mut out = Vec::with_capacity(16 + (w * h * 4) as usize);
        out.extend_from_slice(b"TGXS");
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        for px in image.pixels.iter() {
            out.extend_from_slice(&px.to_srgba_unmultiplied());
        }
        match std::fs::write(to, &out) {
            Ok(()) => log::info!("wrote {w}x{h} frame to {to}"),
            Err(e) => log::error!("could not write {to}: {e}"),
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for Shell {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        // **Before anything is drained.** Senders handed out before this cannot
        // repaint, and the startup jobs below are handed one immediately.
        self.bridge.wake_with(ctx);
        self.keep_tray(ctx, frame);
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.close_to_tray() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                log::info!("close asked for");
            }
        }
        if !self.started {
            self.started = true;
            self.start_up();
            if let Some(view) = shot::view() {
                self.show(view);
            }
            if shot::one_chat() {
                self.summaries.mode = summaries::Mode::OneChat;
            }
            // A photograph is always at 100%, so two of them compare.
            if shot::path().is_none() {
                ctx.set_zoom_factor(self.settings.zoom);
            }
        }
        if std::mem::take(&mut self.zoom_stale) {
            ctx.set_zoom_factor(self.settings.zoom);
        }
        self.follow_system_theme(ctx);
        self.track_window(ctx);
        self.frame_no = self.frame_no.saturating_add(1);
        if self.theme_stale {
            self.theme_stale = false;
            tgx_ui::theme::install(ctx, &self.palette);
        }

        // The whole batch, then one rebuild. Applying an event per frame would
        // make a list of four hundred chats arrive over four hundred frames.
        for event in self.bridge.drain() {
            self.apply(event);
        }
        self.rebuild_rows_if_stale();
        // The analyser's workers report on their own channels, not the
        // bridge's; they wake the window the same way. See `analysis`.
        self.analysis.drain(ctx);
        // What a report contains is a setting; the run reads it off the
        // Analysis view's state when it starts, so it is handed over before
        // any start this frame can happen.
        self.analysis.options(
            self.settings.report_digest,
            self.settings.report_fonts,
            self.settings.report_handles,
        );
        self.analysis.report_waiting(ctx);
        if self.body == View::Analysis {
            self.analysis.follow(&self.settings.output_dir, ctx);
            self.analysis.dropped(ctx);
        }
        // The Summaries view lists the Analysis view's chats, so it opens the
        // same folder the first time it is shown.
        if self.body == View::Summaries {
            self.analysis.follow(&self.settings.output_dir, ctx);
        }
        self.summaries.drain();
        self.summaries_idle(ctx);
        // egui draws nothing on an idle window, so the timer has to ask for the
        // frame it will fire on — otherwise the sync waits for a mouse move.
        if let Some(wait) = self.tick_schedule(std::time::Instant::now()) {
            ctx.request_repaint_after(wait);
        }
        if std::mem::take(&mut self.wants_attention) {
            // Flashes the taskbar button until the window is focused, and does
            // nothing to a window that already is — so a run watched to the
            // end is not interrupted by it.
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
        if let Some(body) = self.notice.take() {
            // Not to a window someone is looking at, and never from a
            // photograph of the window.
            if !ctx.input(|i| i.focused) && shot::path().is_none() {
                match &self.tray {
                    Some(tray) => tray.balloon("Export finished", &body),
                    None => crate::notify::run_finished(frame, &body),
                }
            }
        }
        // The elapsed clock moves every second whether or not an event
        // arrives — a rate-limit wait sends nothing for minutes, and a model
        // reading a part nothing for one.
        if self.exporting || self.summaries.catchup.running() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }

        self.shortcuts(ctx);

        let p = self.palette;
        // Every panel in this window is unfilled but for the page colour, and
        // draws its own hairlines. One frame, declared once.
        //
        // **No backdrop.** A drifting grid was built here to the design's
        // specification and then removed: it asked for a frame continuously,
        // and it drew hairlines across every panel, because the panels are
        // unfilled by design and the grid therefore ran through the type rather
        // than behind it. Do not add it back without solving both.
        let bare = egui::Frame::NONE.fill(p.bg);

        // **The rail first, so it runs the full height of the window.** Where
        // you are is on the left, from top to bottom, and who you are signed
        // in as at its foot — see [`Shell::rail`].
        egui::SidePanel::left("rail")
            .frame(bare)
            .exact_width(chrome::RAIL_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .show(ctx, |ui| self.rail(ui));

        // **One bar: what this view is on the left, what to do on the
        // right.** See [`Shell::top_bar`].
        //
        // **An exact height, because `Ui::set_height` does not give one.** The
        // bar asked for `NAV_HEIGHT` from the inside and the panel still sized
        // itself to its contents, so five 30pt buttons sat in a 34pt strip with
        // their tops against the edge of the window.
        egui::TopBottomPanel::top("top")
            .frame(bare)
            .exact_height(tgx_ui::tokens::metrics::NAV_HEIGHT)
            .show_separator_line(false)
            .show(ctx, |ui| self.top_bar(ui, ctx));

        egui::TopBottomPanel::bottom("status")
            .frame(bare)
            .show_separator_line(false)
            .show(ctx, |ui| self.status_bar(ui));

        // **One body.** See [`View`] for what four permanent panels cost.
        egui::CentralPanel::default()
            .frame(bare)
            .show(ctx, |ui| match self.body {
                View::Chats => self.chat_panel(ui),
                View::Settings => self.settings_panel(ui),
                View::Queue => self.queue_view(ui),
                View::Viewer => self.viewer_panel(ui),
                View::Analysis => self.analysis.panel(ui, &p),
                View::Summaries => self.summaries_panel(ui, ctx),
            });
        // A row's Read, pressed in the frame just drawn.
        if let Some(read) = self.analysis.read.take() {
            self.read(read);
        }
        // A summary's citation, clicked.
        if let Some((read, id)) = self.summaries.cite.take() {
            self.summaries_cite(read, id);
        }
        if let Some((needle, dir)) = self.analysis.search_all.take() {
            self.search_everywhere(needle, dir);
        }

        // Last, so it takes its clicks before anything under it does.
        self.login_panel(ctx);

        // After everything has been drawn, so the frame egui hands back is the
        // finished one. Does nothing at all unless `TGX_SHOT` is set.
        if let Some(to) = shot::path() {
            // The viewer reads its database on a worker; a frame taken while
            // it still says "Reading…" is a photograph of nothing.
            if self.viewer.busy() || self.analysis.busy() || self.summaries.busy() {
                self.shot_busy_until = self.frame_no;
            }
            shot::tick(ctx, self.frame_no.saturating_sub(self.shot_busy_until), &to);
        }
    }

    /// **Quitting mid-export cancels, and then waits.** See the `Drop` impl,
    /// which is where the ordering is argued; this is the hook eframe gives for
    /// the same moment, and it runs before the window is torn down rather than
    /// after.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let t = std::time::Instant::now();
        let mut steps = Vec::new();
        let mut lap = |name: &str, since: &mut std::time::Instant| {
            steps.push(format!("{name} {:.2}s", since.elapsed().as_secs_f64()));
            *since = std::time::Instant::now();
        };
        let mut since = t;
        log::info!("closing: {} job(s) in flight", self.bridge.in_flight());
        // The icon first, so it is not left in the tray for the length of
        // the drain below.
        self.tray = None;
        // The window's place and zoom, kept for the next launch. Saved here
        // and not as they change: a drag is a hundred frames of positions,
        // and only the last one is wanted. A photograph keeps nothing.
        if shot::path().is_none() {
            if let Err(e) = self.settings.save() {
                log::warn!("could not save the window's place: {e}");
            }
        }
        lap("settings", &mut since);
        self.cancel.cancel();
        // The analyser stops between reports, never inside one. Its worker is
        // not the bridge's and nothing here waits for it — as in the analyser's
        // own window. A report being written at the moment of quitting is
        // lost rather than cut short: `refresh::one` renames it into place.
        self.analysis.stop();
        // A summary being written is abandoned; the notes of every part it
        // finished are already kept. A model server this window started goes
        // with it — 15 GB of video memory is not something to leave behind.
        self.summaries.stop();
        self.summaries.keeper.stop();
        lap("model server", &mut since);
        self.bridge.shutdown(std::time::Duration::from_secs(10));
        lap("workers", &mut since);
        // After the drain, so an Open media still writing is not raced. See
        // `tgx_viewer::data::temp_dir` for why the copies do not outlive the
        // window; `main` clears it on the way in as well, for the run that
        // ended without reaching here.
        tgx_viewer::data::clear_temp();
        lap("temp", &mut since);
        log::info!(
            "closed in {:.2}s: {}",
            t.elapsed().as_secs_f64(),
            steps.join(", ")
        );
    }
}

/// The appearances, in the order the Settings panel offers them.
///
/// **The first two are `Palette::named`'s own names**, so a settings file
/// cannot leave the control promising an appearance the palette will not
/// produce. Anything else in the file falls back to dark — see
/// `Palette::named` — and the segmented control then shows Dark, which is
/// what is actually on screen. `system` is resolved here, not there: it is a
/// question for the window, which is the only thing that can ask Windows.
pub(super) const THEMES: [&str; 3] = ["light", "dark", "system"];

/// The palette for Windows' app mode. Dark when it cannot be told, which is
/// the default appearance anyway.
pub(super) fn system_palette(theme: Option<egui::Theme>) -> Palette {
    match theme {
        Some(egui::Theme::Light) => Palette::light(),
        _ => Palette::dark(),
    }
}

/// **Quitting mid-export cancels, and then waits.**
///
/// Both halves matter and they are in this order for a reason. Waiting without
/// cancelling means a queue of ten chats has to run to the end or be killed at
/// the timeout. Cancelling without waiting abandons the in-flight task where it
/// sits, so `Output::close()` never runs — and because the JSON is *streamed*,
/// that leaves a `result.json` that is not truncated but **zero bytes**, the
/// writes still sitting in a buffer.
///
/// `Bridge::shutdown` is what does the waiting, and it waits on the job count
/// rather than on the tokio runtime's own timeout — see the note there for why
/// those are not the same thing. What this adds is the cancel, and the
/// ordering: both calls are made here explicitly rather than left to field drop
/// order, because the export only reaches a `close_all` if it has been told to
/// stop *before* anything starts waiting for it to.
///
/// Kept as well as `App::on_exit`, because a `Shell` dropped without eframe
/// having called that — a panic, or the headless shell in the tests — must
/// still drain.
impl Drop for Shell {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.summaries.stop();
        self.summaries.keeper.stop();
        self.bridge.shutdown(std::time::Duration::from_secs(10));
    }
}

#[cfg(test)]
mod tests;

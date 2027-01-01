//! Analysis: every export under a folder, and a report for each.
//!
//! **This was the analyser's whole window**, `TelegramAnalyser.exe`. It is a
//! view of TelegramTools now, and the folder it opens on is the one the
//! exporter writes into — the exports this window made are the ones it reports
//! on. Pointing it somewhere else is still a paste or a Choose away.
//!
//! **A worker event repaints the window; the window never polls for one.** The
//! job hands back a `std::sync::mpsc::Receiver`, which can only be polled — so
//! the worker also holds a [`Wake`] and calls it on every message. It is built
//! here from the egui context, because `tga-run` has no toolkit in it. Without
//! it nothing appears until some unrelated input causes a frame, which the
//! user experiences as having to move the mouse to make the app work.
//!
//! Everything this view *decides* is in [`tga_run::state`]; what is here is
//! where things sit and what they look like.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::SystemTime;

use eframe::egui::{self, Align, Layout, Sense, Ui};
use tga_run::job::{self, Counted, Request, Wake};
use tga_run::open;
use tga_run::people::Tally;
use tga_run::refresh::{self, Source};
use tga_run::state::{Mark, Outcome, Pick, Scan, Show, Sort, State};
use tgx_ui::components::{
    action, badge, button, field, figure, inside, meta, row, rule, text, tick_mark, EmptyState,
    GUTTER,
};
use tgx_ui::tokens::{space, Palette};

// Every row is this tall — **the chat list's own constant**, not a copy of its
// value, so a title over a caption sits the same in both views and changing
// one cannot leave the other behind.
use super::chats::{ROW_HEIGHT, ROW_TOP};
use super::people::Asked;

/// How wide the filter and the search box are. **Fixed**, for the chat list's
/// reason: a field stretched across the window advertises room for a sentence,
/// and what goes in it is a word. Narrower than there: two of them and two
/// menus share one line, at the smallest window too.
const FILTER_W: f32 = 170.0;

/// The count column: wide enough for `1,486,313`.
const COUNT_W: f32 = 80.0;

/// The mark column: wide enough for `UP TO DATE`, the longest of the six.
const MARK_W: f32 = 96.0;

#[derive(Default)]
pub struct Analysis {
    pub(super) state: State,
    /// The run in progress. `None` between runs.
    run: Option<job::Run>,
    /// Titles and counts arriving for the rows. `None` once the counter has
    /// finished and hung up.
    counts: Option<Receiver<Counted>>,
    /// The folder being read, off the window's thread. Asking about another
    /// replaces it, so a slow answer about the last one is never shown.
    scan: Option<Receiver<Scan>>,
    /// The destination this view last opened on, by itself. `None` until the
    /// view is first shown, so a launch that never opens Analysis never
    /// scans a drive for it.
    followed: Option<String>,
    /// A row's Read, pressed this frame: the database and the chat in it. The
    /// shell takes it and opens the Viewer — this view has no Viewer to open.
    pub(super) read: Option<Read>,
    /// Exports the exporter has finished, waiting for the analyser: the
    /// database file or the export folder of each. See [`Analysis::report_later`].
    waiting: Vec<PathBuf>,
    /// The search box's buffer: text to find in every database's messages.
    /// Not the filter beside it, which matches export titles.
    search: String,
    /// A search, pressed this frame, and the folder it is of. The shell takes
    /// it and shows the results in the reader, as it takes a row's Read.
    pub(super) search_all: Option<(String, String)>,
    /// Ctrl+F was pressed: the filter box takes the focus when next drawn.
    pub(super) focus_filter: bool,
    /// Everybody in the listed exports, counted once each. Shown in place of
    /// the list while open.
    people: super::people::People,
    /// The count behind it, while one runs.
    people_count: Option<Receiver<Tally>>,
}

/// What a click on one of a row's own actions asked for.
enum RowAction {
    Open(PathBuf),
    Report(PathBuf),
    Read(Read),
    Reveal(PathBuf),
}

/// What a row's Read hands the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub path: PathBuf,
    pub chat_id: i64,
    pub title: String,
}

/// What the Viewer opens for a Read — a row's, or a summary's citation.
impl From<Read> for tgx_viewer::data::Database {
    fn from(read: Read) -> Self {
        tgx_viewer::data::Database {
            chat_id: read.chat_id,
            title: read.title,
            path: read.path,
        }
    }
}

/// What a worker calls after every send: a repaint of this window.
fn wake(ctx: &egui::Context) -> Wake {
    let ctx = ctx.clone();
    Arc::new(move || ctx.request_repaint())
}

impl Analysis {
    /// Point the view at the destination: the first time it is shown, and
    /// again whenever the destination changes in Settings — **unless the
    /// folder was pointed somewhere else by hand**, which is a choice the next
    /// edit to Settings must not undo.
    ///
    /// A photograph never opens the real destination, because the rows are
    /// chat titles and a shot is something that gets pasted into an issue; it
    /// lists `TGX_SHOT_ANALYSIS` or nothing.
    pub(super) fn follow(&mut self, output_dir: &str, ctx: &egui::Context) {
        // Not mid-run: the rows are the run's. The change is picked up on the
        // first frame after it finishes.
        if self.followed.as_deref() == Some(output_dir) || self.state.running {
            return;
        }
        let first = self.followed.is_none();
        let ours = self
            .followed
            .as_deref()
            .is_some_and(|old| Path::new(old) == self.state.folder().unwrap_or_default());
        self.followed = Some(output_dir.to_string());
        if !(first || ours) {
            return;
        }
        let folder = if super::shot::path().is_some() {
            if !first {
                return;
            }
            super::shot::analysis()
        } else {
            Some(output_dir.to_string()).filter(|d| !d.trim().is_empty())
        };
        if let Some(folder) = folder {
            self.set_path(Path::new(&folder), ctx);
        }
    }

    /// Whether a worker still has something to say — for the screenshot,
    /// which must not photograph a list whose figures are still blank.
    pub(super) fn busy(&self) -> bool {
        self.scan.is_some()
            || self.counts.is_some()
            || self.run.is_some()
            || self.people_count.is_some()
    }

    /// Bring the saved list in this folder up to date with every listed
    /// export, off the paint thread: only what changed is read.
    fn count_people(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.people_dir() else {
            return;
        };
        let targets: Vec<_> = self
            .state
            .entries
            .iter()
            .map(|e| e.target.clone())
            .collect();
        self.people.working = Some(format!("reading 0 of {} exports", targets.len()));
        self.people_count = Some(tga_run::people::count(
            dir,
            targets,
            self.state.handles_only,
            wake(ctx),
        ));
    }

    /// Where this folder's `people.json` is. A database pointed at directly
    /// keeps its list in its own folder.
    fn people_dir(&self) -> Option<PathBuf> {
        self.state
            .root
            .clone()
            .map(|f| if f.is_file() { refresh::beside(&f) } else { f })
    }

    /// The folder changed: what was counted is somebody else's list.
    fn forget_people(&mut self) {
        self.people = Default::default();
        self.people_count = None;
    }

    fn drain_people(&mut self) {
        let Some(rx) = &self.people_count else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(Tally::Read { done, of }) => {
                    self.people.working = Some(format!("reading {done} of {of} exports"));
                }
                Ok(Tally::Done(list)) => {
                    self.people.set(list);
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                // Gone without its list: it crashed.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.people.working = None;
                    self.state.status = format!("Counting people failed: {LOST}");
                    break;
                }
            }
        }
        self.people_count = None;
    }

    /// Read the folder in the field, off the paint thread. What it holds goes
    /// on screen in [`Self::drain_scan`].
    fn rescan(&mut self, ctx: &egui::Context) {
        self.forget_people();
        let Some(root) = self.state.folder() else {
            self.scan = None;
            self.state.show_scan(None);
            return;
        };
        self.state.status = "Reading the folder…".into();
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = wake(ctx);
        std::thread::Builder::new()
            .name("tga-scan".into())
            .spawn(move || {
                let _ = tx.send(Scan::of(root));
                wake();
            })
            .expect("the OS refused a worker thread");
        self.scan = Some(rx);
    }

    /// The folder has been read: show it, and send whatever is new off to be
    /// counted. Not mid-run — the rows are the run's — so it waits for the end.
    fn drain_scan(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.scan.as_ref().filter(|_| !self.state.running) else {
            return;
        };
        match rx.try_recv() {
            Ok(scan) => {
                let todo = self.state.show_scan(Some(scan));
                self.count(todo, ctx);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.state.status = format!("Reading the folder failed: {LOST}");
            }
        }
        self.scan = None;
    }

    /// F5: read the folder again. Not mid-run — the rows are the run's.
    pub(super) fn reload(&mut self, ctx: &egui::Context) {
        if !self.state.running {
            self.rescan(ctx);
        }
    }

    fn set_path(&mut self, path: &Path, ctx: &egui::Context) {
        self.state.path = path.to_string_lossy().into_owned();
        self.rescan(ctx);
    }

    fn count(&mut self, todo: Vec<Source>, ctx: &egui::Context) {
        if !todo.is_empty() {
            // Replacing the receiver drops the last one: a count still running
            // for a folder no longer on screen sends into nothing and stops.
            self.counts = Some(job::count(todo, self.state.generation, wake(ctx)));
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let targets = self.state.start();
        self.spawn(targets, ctx);
    }

    /// One row's Make report: that row alone, whatever is ticked.
    fn start_one(&mut self, path: &Path, ctx: &egui::Context) {
        let targets = self.state.start_one(path);
        self.spawn(targets, ctx);
    }

    /// What every report contains — Settings › Analysis. Held on the state
    /// because that is what `spawn` builds the request from, and what the
    /// analyser's own tests drive.
    pub(super) fn options(&mut self, digest: bool, fonts: bool, handles: bool) {
        self.state.write_digest = digest;
        self.state.embed_fonts = fonts;
        self.state.handles_only = handles;
    }

    /// "Report after export": a chat the exporter has just finished, to be
    /// reported on as soon as the analyser is free. See
    /// [`Analysis::report_waiting`].
    pub(super) fn report_later(&mut self, export: PathBuf) {
        if !self.waiting.contains(&export) {
            self.waiting.push(export);
        }
    }

    #[cfg(test)]
    pub(super) fn waiting(&self) -> &[PathBuf] {
        &self.waiting
    }

    /// Start a run on whatever exports finished while the analyser was busy —
    /// all of them, one run. Called every frame; does nothing mid-run, so the
    /// chats that finish during one are picked up by the next.
    pub(super) fn report_waiting(&mut self, ctx: &egui::Context) {
        if self.state.running || self.waiting.is_empty() {
            return;
        }
        let targets: Vec<_> = std::mem::take(&mut self.waiting)
            .iter()
            .filter_map(|p| tga_run::refresh::target_for(p))
            .collect();
        let targets = self.state.start_these(targets);
        self.spawn(targets, ctx);
    }

    fn spawn(&mut self, targets: Option<Vec<tga_run::refresh::Target>>, ctx: &egui::Context) {
        let Some(targets) = targets else {
            return;
        };
        self.spawn_request(targets, None, ctx);
    }

    /// One report over every ticked row, into the folder.
    fn start_together(&mut self, ctx: &egui::Context) {
        if let Some((root, targets)) = self.state.start_together() {
            self.spawn_request(targets, Some(root), ctx);
        }
    }

    fn spawn_request(
        &mut self,
        targets: Vec<tga_run::refresh::Target>,
        together: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        let request = Request {
            targets,
            write_digest: self.state.write_digest,
            embed_fonts: self.state.embed_fonts,
            handles_only: self.state.handles_only,
            together,
        };
        self.run = Some(job::spawn(request, wake(ctx)));
    }

    /// Stop after the reports in hand. Also what quitting does — see
    /// `Shell::on_exit`.
    pub(super) fn stop(&mut self) {
        if let Some(run) = &self.run {
            run.stop();
            self.state.stopping = true;
            self.state.status = "Stopping after the reports in hand".into();
        }
    }

    /// Apply everything the workers have said since the last frame.
    ///
    /// Every frame, whichever view is showing: a run carries on while someone
    /// looks at the chat list, and its rows must be right when they come back.
    /// In a batch, because a run emits one message per topic it reads, and a
    /// ten-topic export would otherwise be ten frames nobody sees.
    pub(super) fn drain(&mut self, ctx: &egui::Context) {
        self.drain_scan(ctx);
        self.drain_counts();
        self.drain_run();
        self.drain_people();
        // What the rescan ending a run found, once no count is running —
        // starting one drops the last (`State::take_uncounted`).
        if self.counts.is_none() {
            let todo = self.state.take_uncounted();
            self.count(todo, ctx);
        }
    }

    fn drain_counts(&mut self) {
        if let Some(rx) = &self.counts {
            let mut batch = Vec::new();
            let finished = loop {
                match rx.try_recv() {
                    Ok(counted) => batch.push(counted),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break false,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break true,
                }
            };
            for counted in batch {
                self.state.apply_count(counted);
            }
            if finished {
                self.counts = None;
            }
        }
    }

    fn drain_run(&mut self) {
        let Some(run) = &self.run else {
            return;
        };
        let mut batch = Vec::new();
        let hung_up = loop {
            match run.events.try_recv() {
                Ok(event) => batch.push(event),
                Err(e) => break e == std::sync::mpsc::TryRecvError::Disconnected,
            }
        };
        for event in batch {
            self.state.apply(event);
        }
        if hung_up && self.state.running {
            end_lost_run(&mut self.state);
        }
        if !self.state.running {
            // The worker is finished with; dropping the receiver is what lets a
            // second run start clean.
            self.run = None;
        }
    }

    fn browse(&mut self, ctx: &egui::Context) {
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Choose an export, or the folder the exporter syncs into")
            .pick_folder()
        {
            self.set_path(&dir, ctx);
        }
    }

    /// A folder — or a database — dropped anywhere on the window, while this
    /// view is showing.
    ///
    /// The window is the target rather than the field, which is a small one.
    /// The first directory wins, or the first file that is a database: those
    /// are the two things an export can be.
    pub(super) fn dropped(&mut self, ctx: &egui::Context) {
        if self.state.running {
            return;
        }
        let dirs: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .filter(|p| tga_run::can_open(p))
                .collect()
        });
        if let Some(dir) = dirs.into_iter().next() {
            self.set_path(&dir, ctx);
        }
    }

    fn open_report(&mut self, path: &Path) {
        if let Err(e) = open::open(path) {
            // The report may have been deleted, or the drive unplugged. The
            // status line says so rather than a dialog from the shell.
            self.state.status = e;
        }
    }

    /// The view's half of the top bar: the folder, and what to do with it.
    ///
    /// Right to left from the far end, so what is listed first lands furthest
    /// right and the field takes whatever is left.
    pub(super) fn bar(&mut self, ui: &mut Ui, ctx: &egui::Context, p: &Palette) {
        let running = self.state.running;
        let label = report_label(self.state.selected.len(), running);
        let root = self.state.root.clone().filter(|r| r.is_dir());
        // People has its own head, with its own way back.
        if self.people.open {
            return;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // **The one red.** Everything else on the bar leads to it.
            if button(ui, &label, self.state.ready(), true, p).clicked() {
                self.start(ctx);
            }
            // Stop stands in for the button a run disables, so a narrow window
            // still has room for the path.
            if running {
                if button(ui, "Stop", !self.state.stopping, false, p).clicked() {
                    self.stop();
                }
            } else if button(
                ui,
                "One report for all",
                self.state.ready_together(),
                false,
                p,
            )
            .on_hover_text("A single report over every ticked chat, written into this folder")
            .clicked()
            {
                self.start_together(ctx);
            }
            ui.add_space(space::STEP);
            if button(ui, "People", !self.state.entries.is_empty(), false, p)
                .on_hover_text(
                    "Everybody who wrote in these exports, and how much. Saved in \
                     people.json here, and brought up to date each time.",
                )
                .clicked()
            {
                self.people.open = true;
                if self.people_count.is_none() {
                    self.count_people(ctx);
                }
            }
            if button(ui, "Open folder", root.is_some(), false, p).clicked() {
                if let Some(dir) = &root {
                    if let Err(e) = open::reveal(dir) {
                        self.state.status = e;
                    }
                }
            }
            if button(ui, "Choose", !running, false, p).clicked() {
                self.browse(ctx);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let width = ui.available_width();
                // Pasting a path out of Explorer is how this view is actually
                // used, so the field is a field and not a label beside a
                // Choose button.
                // Read on Enter or on leaving the field, never per letter:
                // half a path is some other folder, and a scan also renames
                // the old `report.html` it finds.
                let left = ui
                    .add_enabled(
                        !running,
                        field(&mut self.state.path, p)
                            .hint_text(r"C:\...\telegram export")
                            .desired_width(width),
                    )
                    .lost_focus();
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                if left && (enter || self.state.folder() != self.state.root) {
                    self.rescan(ctx);
                }
            });
        });
    }

    /// The body: the list between its filter row and its foot.
    pub(super) fn panel(&mut self, ui: &mut Ui, p: &Palette) {
        if self.people.open {
            let idle = self.people_count.is_none();
            let update = [(
                "Update list",
                idle,
                "Read every export that changed since the last time, and save the list",
            )];
            let known = super::people::Known { telegram: None };
            match self.people.panel(ui, &update, &known, p) {
                Some(Asked::Action(_)) => self.count_people(&ui.ctx().clone()),
                Some(Asked::Remove(id)) => {
                    if let Some(dir) = self.people_dir() {
                        remove_people(&mut self.people, &dir, &id, &mut self.state.status);
                    }
                }
                None => {}
            }
            return;
        }
        let bare = egui::Frame::NONE.fill(p.bg);
        if self.state.entries.is_empty() {
            let empty = if self.scan.is_some() {
                EmptyState::new("Reading the folder…", None)
            } else if self.state.root.is_none() {
                EmptyState::new(
                    "Choose an export",
                    Some(
                        "Choose the folder your chats were exported into, by this app or by \
                         Telegram Desktop: paste its path above and press Enter, press \
                         Choose, or drop it on the window."
                            .into(),
                    ),
                )
            } else {
                EmptyState::new(
                    "No exports here",
                    Some(
                        "This folder has no exported chats in it. Export one under Chats, or \
                         choose another folder. An export is a folder with a result.json, \
                         or a .sqlite database."
                            .into(),
                    ),
                )
            };
            egui::CentralPanel::default()
                .frame(bare)
                .show_inside(ui, |ui| empty.show(ui, p, true));
            return;
        }
        // Head and foot as panels, the list in what is left: a panel
        // measures itself, so nothing here is a height measured by hand.
        egui::TopBottomPanel::top("analysis-head")
            .frame(bare)
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                ui.add_space(space::STEP);
                self.filter_row(ui, p);
                ui.add_space(space::STEP);
                rule(ui, p);
            });
        egui::TopBottomPanel::bottom("analysis-foot")
            .frame(bare)
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                rule(ui, p);
                ui.add_space(space::STEP);
                self.foot(ui, p);
                ui.add_space(space::STEP);
            });
        egui::CentralPanel::default()
            .frame(bare)
            .show_inside(ui, |ui| self.list(ui, p));
    }

    /// Filter, show and sort — one row, gathered at the left.
    fn filter_row(&mut self, ui: &mut Ui, p: &Palette) {
        row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = space::STEP;
            let filter = ui.add(
                field(&mut self.state.filter, p)
                    .hint_text("Filter exports…  Ctrl+F")
                    .desired_width(FILTER_W),
            );
            if std::mem::take(&mut self.focus_filter) {
                filter.request_focus();
            }
            ui.label(meta("Show", p));
            egui::ComboBox::from_id_salt("analysis-show")
                .selected_text(text(self.state.show.label(), p))
                .width(140.0)
                .show_ui(ui, |ui| {
                    for option in Show::ALL {
                        ui.selectable_value(&mut self.state.show, option, text(option.label(), p));
                    }
                });
            ui.label(meta("Sort", p));
            egui::ComboBox::from_id_salt("analysis-sort")
                .selected_text(text(self.state.sort.label(), p))
                .width(160.0)
                .show_ui(ui, |ui| {
                    for option in Sort::ALL {
                        ui.selectable_value(&mut self.state.sort, option, text(option.label(), p));
                    }
                });
            // **Inside the messages, not the titles**: every database here,
            // earlier versions and deleted messages included. Enter searches —
            // it reads every message, and a scan per keystroke would queue one
            // per letter.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let typed = ui.add(
                    field(&mut self.search, p)
                        .hint_text("Search all messages…")
                        .desired_width(FILTER_W),
                );
                let needle = self.search.trim();
                if typed.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !needle.is_empty()
                {
                    if let Some(dir) = &self.state.root {
                        self.search_all =
                            Some((needle.to_string(), dir.to_string_lossy().into_owned()));
                    }
                }
            });
        });
    }

    fn list(&mut self, ui: &mut Ui, p: &Palette) {
        let visible = self.state.visible();
        if visible.is_empty() {
            EmptyState::new(
                format!(
                    "Nothing matches \u{201c}{}\u{201d}",
                    self.state.filter.trim()
                ),
                Some("Clear the filter, or show every export.".into()),
            )
            .show(ui, p, true);
            return;
        }
        // Read once a frame and carried down, rather than one clock read per
        // row for an answer that cannot change between two of them.
        let now = SystemTime::now();
        egui::ScrollArea::vertical()
            .id_salt("analysis-list")
            .auto_shrink([false, false])
            .show_rows(ui, ROW_HEIGHT, visible.len(), |ui, range| {
                for i in range {
                    self.export_row(ui, visible[i], now, p);
                }
            });
    }

    /// One export.
    fn export_row(&mut self, ui: &mut Ui, index: usize, now: SystemTime, p: &Palette) {
        let entry = self.state.entries[index].clone();
        let path = entry.target.path().to_path_buf();
        let ticked = self.state.selected.contains(&path);

        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
        // A ticked row is a filled row, and a hovered one too: the whole row is
        // the hit target, and a small box was the only thing saying which rows
        // were chosen.
        if ticked || response.hovered() {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, p.surface);
        }

        let mut act = None;
        inside(ui, rect, GUTTER, |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            // Painted, not clickable: the row is the control.
            tick_mark(ui, ticked, p);
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // The row's one number, laid out first so a long title cannot
                // push it off the panel. Blank, not zero, until counted.
                let count = entry
                    .messages
                    .map(|n| tgx_ui::thousands(n as i64))
                    .unwrap_or_default();
                // Fixed columns, and the figure set flush right in its own:
                // `add_sized` centres, and a column of centred numbers does
                // not line its digits up.
                ui.allocate_ui_with_layout(
                    egui::vec2(COUNT_W, ROW_HEIGHT),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        // A child ui reports what its contents used, not what
                        // it was offered; this is what makes the column fixed.
                        ui.set_min_size(egui::vec2(COUNT_W, ROW_HEIGHT));
                        ui.label(figure(count, p));
                    },
                );
                ui.add_space(space::STEP);

                // **The accent is this run**, as in Activity: the row being
                // read now and nothing else. A row that needs a report is ink,
                // one that does not is quiet. A badge, not capitals: the
                // state is a word to read, in a box that says it is a state.
                let mark = entry.mark();
                ui.allocate_ui_with_layout(
                    egui::vec2(MARK_W, ROW_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_min_size(egui::vec2(MARK_W, ROW_HEIGHT));
                        badge(ui, mark.label(), super::queue::mark_tone(mark), p);
                    },
                );
                ui.add_space(space::STEP);

                // **The row's three actions**, right to left so they read
                // Read · report · Show in folder. Each sits on top of the row
                // and takes its own click, so acting on a row does not also
                // tick it. Sentence case: they are verbs, not labels.
                if action(ui, meta("Show in folder", p), true).clicked() {
                    act = Some(RowAction::Reveal(entry.target.home()));
                }
                ui.add_space(space::STEP);
                // Open when there is a current report to open; make one when
                // there is not, or it is out of date. Off while any run goes:
                // one analyser at a time.
                match (mark, entry.report()) {
                    (Mark::Current, Some(report)) => {
                        if action(ui, text("Open report", p), true).clicked() {
                            act = Some(RowAction::Open(report.to_path_buf()));
                        }
                    }
                    _ => {
                        let idle = !self.state.running;
                        if action(ui, text("Make report", p), idle).clicked() {
                            act = Some(RowAction::Report(path.clone()));
                        }
                    }
                }
                ui.add_space(space::STEP);
                // Read is a database's alone — a folder export is Desktop's
                // HTML, which a browser already reads — and needs the chat id,
                // which arrives with the count.
                if let Some(chat_id) = entry.chat_id {
                    if action(ui, text("Read", p), true).clicked() {
                        act = Some(RowAction::Read(Read {
                            path: path.clone(),
                            chat_id,
                            title: entry.title.clone(),
                        }));
                    }
                }
                ui.add_space(space::STEP);

                // Title over caption, one block.
                ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add_space(ROW_TOP);
                    ui.add(egui::Label::new(text(&entry.title, p)).truncate());
                    ui.add(egui::Label::new(meta(entry.caption(now), p)).truncate());
                });
            });
        });

        // The row's actions again, where a right-click looks, and the path.
        response.context_menu(|ui| {
            if let Some(chat_id) = entry.chat_id {
                if ui.button("Read").clicked() {
                    act = Some(RowAction::Read(Read {
                        path: path.clone(),
                        chat_id,
                        title: entry.title.clone(),
                    }));
                    ui.close();
                }
            }
            if let Some(report) = entry.report() {
                if ui.button("Open report").clicked() {
                    act = Some(RowAction::Open(report.to_path_buf()));
                    ui.close();
                }
            }
            if ui
                .add_enabled(!self.state.running, egui::Button::new("Make report"))
                .clicked()
            {
                act = Some(RowAction::Report(path.clone()));
                ui.close();
            }
            if ui.button("Show in folder").clicked() {
                act = Some(RowAction::Reveal(entry.target.home()));
                ui.close();
            }
            if ui.button("Copy path").clicked() {
                ui.ctx().copy_text(path.display().to_string());
                ui.close();
            }
        });

        match act {
            Some(RowAction::Open(report)) => self.open_report(&report),
            Some(RowAction::Report(path)) => self.start_one(&path, &ui.ctx().clone()),
            Some(RowAction::Read(read)) => self.read = Some(read),
            Some(RowAction::Reveal(dir)) => {
                if let Err(e) = open::reveal(&dir) {
                    self.state.status = e;
                }
            }
            None if response.clicked() => self.state.toggle(&path),
            None => {}
        }
    }

    /// The selection verbs and what is ticked — **and nothing else.**
    ///
    /// Embed fonts, Write the digest and Handles only sat here too, held for
    /// the session, so the foot mixed "which exports" with "what a report
    /// contains" and the second was forgotten at every launch. They are
    /// Settings › Analysis now.
    fn foot(&mut self, ui: &mut Ui, p: &Palette) {
        row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = space::STEP;
            for (label, pick) in [
                ("All", Pick::All),
                ("None", Pick::None),
                ("Needs a report", Pick::Behind),
            ] {
                // Flat, as the chat list's are: these refine a selection the
                // rows already show, and boxes here would outweigh the bar.
                if action(ui, text(label, p), true).clicked() {
                    self.state.select(pick);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(figure(self.state.selection_label(), p));
                if let Some(combined) = self.state.combined.clone() {
                    if action(ui, text("Open combined", p), !self.state.running).clicked() {
                        self.open_report(&combined);
                    }
                }
            });
        });
    }

    /// The analyser's line for the window's status bar, while Analysis
    /// shows: what it is doing, and how far through the run.
    ///
    /// It had a status line of its own, above the window's — two status
    /// lines, one over the other, the upper one in capitals. One bar, with
    /// whoever is speaking in it.
    pub(super) fn status(&self) -> (String, String) {
        let right = if self.state.running {
            format!("{} of {}", self.state.done, self.state.of)
        } else {
            String::new()
        };
        (self.state.status.clone(), right)
    }

    /// The run's fill, for the bar's rule. `None` between runs.
    pub(super) fn fill(&self) -> Option<f32> {
        self.state.fill()
    }
}

/// What is said of a worker that went without an ending.
const LOST: &str = "it stopped unexpectedly. The log says why";

/// The run's worker hung up without `Finished` — it crashed — so the rows it
/// was reading failed and the run is over. Left alone, the view said "Making
/// reports" until the window was restarted.
fn end_lost_run(state: &mut State) {
    let mut lost: Vec<PathBuf> = state
        .entries
        .iter()
        .filter(|e| e.outcome == Outcome::Running)
        .map(|e| e.target.path().to_path_buf())
        .collect();
    // The combined report, or a chat that is no row here.
    if lost.is_empty() {
        lost.push(state.root.clone().unwrap_or_default());
    }
    for path in lost {
        state.apply(job::Progress::Failed {
            path,
            error: LOST.into(),
        });
    }
    state.apply(job::Progress::Finished { stopped: true });
}

/// Take a chat out of the saved list in `dir` and show what is left; a
/// failure goes to `status`. Both People screens' Remove.
///
/// shortcut: on the paint thread — one read and one write of `people.json`, a
/// blink for a few thousand people; move it to a worker if lists grow large.
pub(super) fn remove_people(
    people: &mut super::people::People,
    dir: &Path,
    id: &str,
    status: &mut String,
) {
    match tga_run::people::remove(dir, id) {
        Ok(list) => {
            people.set(list);
            *status = "Removed from the saved list".into();
        }
        Err(e) => *status = format!("Could not remove it: {e:#}"),
    }
}

/// What the Analysis view's primary says.
pub(super) fn report_label(ticked: usize, running: bool) -> String {
    match (running, ticked) {
        (true, _) => "Making reports".into(),
        (false, 0) => "Make report".into(),
        (false, 1) => "Make 1 report".into(),
        (false, n) => format!("Make {n} reports"),
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::Color32;
    use tgx_ui::tokens::Palette;

    /// The report's own value for a token, as it writes it into the stylesheet.
    fn from_report(name: &str) -> Color32 {
        let text = tga_run::report_colour(name);
        let rgb = u32::from_str_radix(text.trim_start_matches('#'), 16).expect("hex");
        tgx_ui::tokens::hex(rgb)
    }

    #[test]
    fn the_dark_window_and_the_report_name_the_same_colours() {
        // The window's palette comes from `tgx-ui` and the report's from its
        // own stylesheet. If the dark palette moves, the report written here
        // and the window that wrote it stop being one product, and this is
        // where that shows. Dark only: the report has one appearance.
        let p = Palette::dark();
        for (name, ours) in [
            ("bg", p.bg),
            ("fg", p.fg),
            ("muted", p.muted),
            ("hairline", p.hairline),
            ("rule", p.rule),
            ("surface", p.surface),
            ("accent", p.accent),
            ("accent_fg", p.accent_fg),
        ] {
            assert_eq!(
                ours,
                from_report(name),
                "{name} has drifted from the report's stylesheet"
            );
        }
    }

    #[test]
    fn a_run_whose_worker_crashed_ends_as_a_failure() {
        let mut state = super::State::default();
        state.running = true;
        super::end_lost_run(&mut state);
        assert!(!state.running);
        assert!(state.status.contains("1 failed"), "{}", state.status);
    }

    #[test]
    fn a_folder_is_read_off_the_window_and_the_last_one_asked_for_wins() {
        let base = std::env::temp_dir().join(format!("tt-app-scan-{}", std::process::id()));
        for name in ["A", "B"] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("result.json"), b"{}").expect("write");
        }
        let ctx = super::egui::Context::default();
        let mut a = super::Analysis::default();
        a.set_path(&base.join("A"), &ctx);
        assert!(a.state.root.is_none(), "nothing is read on this thread");
        a.set_path(&base.join("B"), &ctx);
        let t = std::time::Instant::now();
        while a.scan.is_some() && t.elapsed().as_secs() < 10 {
            a.drain(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(a.state.root, Some(base.join("B")));
        assert_eq!(a.state.entries.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_launch_that_never_opens_analysis_scans_nothing() {
        let analysis = super::Analysis::default();
        assert!(analysis.followed.is_none());
        assert!(analysis.state.root.is_none());
        assert!(!analysis.busy());
    }
}

use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{layout::Rect, widgets::ListState};
use uuid::Uuid;

use crate::Result;
use crate::config::{BorderStyle, TaskMarkerStyle};
use crate::input::TextInput;
use crate::markup::DisplayText;
use crate::model::{
    SectionView, Task, TaskStatus, Template, input_section_name, input_task_body,
    invalid_section_name, parse_task_input, reconcile_active_view, reconcile_section_order,
    section_tabs_of, single_line_character, view_includes_task,
};
use crate::status_message::StatusMessage;
use crate::storage::Storage;

pub(crate) mod finder;
pub(crate) mod templates;

use finder::{FinderViewport, TaskFinder};
use templates::{TemplateAction, TemplatePicker, TemplateViewport};

const HISTORY_LIMIT: usize = 256;

// The name the section picker matches [-] by.
const UNSECTIONED_NAME: &str = "unsectioned";

// A count or `s` prefix is forgotten this long after its last key, so a stray digit typed
// now cannot turn a much later `j` into a jump.
const PREFIX_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn task_noun(count: usize) -> &'static str {
    if count == 1 { "task" } else { "tasks" }
}

// The text an add or edit input submits as a task: trimmed, and None when it is blank or a
// chosen section with nothing after it.
fn submitted_task_text(input: &TextInput) -> Option<String> {
    let text = input.text().trim();
    let bare_section =
        input_section_name(input.text()).is_some() && input_task_body(input.text()).is_empty();

    (!text.is_empty() && !bare_section).then(|| text.to_owned())
}

// What a task's row shows: its body, after its section prefix when `with_section`, with links
// as their titles or shortened URLs and emphasis markers removed.
pub(crate) fn task_display_text(task: &Task, with_section: bool) -> DisplayText {
    let section = if with_section {
        task.section.as_deref()
    } else {
        None
    };

    // Task validation rules out control characters; keep any from breaking the row anyway.
    let single_line = |text: &str| -> String { text.chars().map(single_line_character).collect() };
    let section = section.map(single_line);
    let body = single_line(&task.text);

    crate::markup::display_text(section.as_deref(), &body)
}

// The line-editing keys that every text input shares.
fn edit_text_input(input: &mut TextInput, code: KeyCode) {
    match code {
        KeyCode::Backspace => input.delete_before(),
        KeyCode::Delete => input.delete_after(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.set_cursor(0),
        KeyCode::End => input.set_cursor(input.text().len()),
        KeyCode::Char(character) if !character.is_control() => {
            input.insert(single_line_character(character).encode_utf8(&mut [0; 4]))
        }
        _ => {}
    }
}

// Typing and moving the cursor repeat while a key is held in any text input.
fn repeats_while_typing(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Char(_)
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
    )
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AddPlacement {
    End,
    Below,
    Above,
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Normal,
    Adding(TextInput, AddPlacement),
    Editing {
        index: usize,
        input: TextInput,
    },
    Searching {
        input: TextInput,
        original: Option<usize>,
    },
    // Typing a new name for the current section tab, inside the tab bar.
    RenamingSection {
        input: TextInput,
    },
    // Picking a section tab by fuzzy name, typed into the tab bar in place of [*]. The view
    // previews the focused match; `original` is where Esc returns to.
    PickingSectionTab {
        input: TextInput,
        // Matching tabs, best first: [-] and named sections, never [*].
        matches: Vec<SectionView>,
        // The query `matches` were found for, which tells edits apart from cursor moves.
        matched_query: String,
        original: NavigationCheckpoint,
    },
    ConfirmClearNonCarried,
    // Choosing a section to move the selected task to, in a dialog over the checklist (`M`).
    MovingTask(TaskMove),
    // Asking before the move creates the section the picker's focused `MoveTarget::New`
    // names. Cancelling returns to the picker as it was.
    ConfirmNewSection(TaskMove),
    // Asking whether a pasted list becomes separate tasks, in a dialog over the checklist.
    ConfirmPaste(PastedList),
    // The read-only keyboard reference opened with `?`. Drawing keeps `scroll` within
    // `max_scroll` (the offset that shows the last line) and records `page`, the content rows
    // that fit, so the scroll keys never depend on the terminal size directly.
    Help {
        scroll: usize,
        max_scroll: usize,
        page: usize,
    },
    // The templates screen opened with `i`, drawn in place of the checklist; see `templates`.
    Templates(TemplatePicker),
    // The task finder opened with `f`, drawn in place of the checklist; see `finder`.
    FindingTask(TaskFinder),
}

impl Mode {
    // The single-line input that each typing mode edits.
    fn text_input_mut(&mut self) -> Option<&mut TextInput> {
        match self {
            Mode::Adding(input, _)
            | Mode::Editing { input, .. }
            | Mode::Searching { input, .. }
            | Mode::RenamingSection { input }
            | Mode::PickingSectionTab { input, .. }
            | Mode::MovingTask(TaskMove { input, .. }) => Some(input),
            Mode::Templates(picker) => picker.text_input_mut(),
            Mode::FindingTask(finder) => Some(&mut finder.input),
            Mode::Normal
            | Mode::ConfirmClearNonCarried
            | Mode::ConfirmNewSection(_)
            | Mode::ConfirmPaste(_)
            | Mode::Help { .. } => None,
        }
    }
}

// A list pasted while browsing or adding, waiting for confirmation. `tasks` are what Enter
// adds; `text` is the paste as it came, which `J` joins into one line of the add prompt.
#[derive(Debug, PartialEq)]
pub struct PastedList {
    pub tasks: Vec<Task>,
    text: String,
    // The add prompt the paste interrupted, which Esc returns to; None while browsing.
    adding: Option<(TextInput, AddPlacement)>,
}

// The section picker for moving the task at `index`. `targets` are found for `matched_query`,
// which tells edits of the query apart from cursor moves; `focused` indexes `targets`.
#[derive(Debug, PartialEq)]
pub struct TaskMove {
    index: usize,
    pub input: TextInput,
    pub targets: Vec<MoveTarget>,
    pub focused: usize,
    matched_query: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MoveTarget {
    // [-] or a named section, with the name it is shown and matched by: "unsectioned" for
    // [-], else the tab label.
    Existing { view: SectionView, name: String },
    // A section no task uses yet, spelled as typed.
    New(String),
}

// Where navigation stood when the section picker opened. Previews change the view,
// selection, and scrolling freely; cancelling puts all of them back.
#[derive(Debug, PartialEq)]
pub struct NavigationCheckpoint {
    view: SectionView,
    selected: Option<usize>,
    scroll: usize,
    tab_scroll: usize,
    reveal_selection: bool,
}

// A tab and the task selected in it, for `'` to return to. The task is kept by id rather than
// index, so it is still found after tasks are added, removed, or reordered.
#[derive(Debug, Clone, PartialEq)]
struct Position {
    view: SectionView,
    task: Option<Uuid>,
}

impl Position {
    fn new(view: SectionView, tasks: &[Task], selected: Option<usize>) -> Self {
        let task = selected
            .and_then(|index| tasks.get(index))
            .map(|task| task.id);

        Self { view, task }
    }
}

// Existing section names suggested while adding or editing, and the `current` one shown as
// dim text after the cursor. They only exist while the input is a single partial word with the
// cursor at its end.
struct SectionSuggestions {
    labels: Vec<String>,
    current: usize,
}

#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
struct HistoryEntry {
    tasks: Vec<Task>,
    section_order: Vec<String>,
    selected: Option<usize>,
    view: SectionView,
    // The view the change from this snapshot arrived at. Undo and redo return to `view` only
    // while the user is still in `resulting_view`, so a later manual tab switch is kept.
    resulting_view: SectionView,
    // Describes the change from this snapshot to the next state, e.g. "delete task".
    label: String,
}

// The navigation that tasks.json holds, so a clean exit only writes when the selection or tab
// has changed since, or when the file still uses an older schema.
struct Persisted {
    selected: Option<usize>,
    view: SectionView,
    needs_migration: bool,
}

impl Persisted {
    // Write a complete document, and only once that succeeds, record what it holds.
    fn save(
        &mut self,
        storage: &Storage,
        tasks: &[Task],
        section_order: &[String],
        selected: Option<usize>,
        view: &SectionView,
    ) -> Result<()> {
        storage.save_checklist(tasks, section_order, selected, view.saved_key())?;

        self.selected = crate::storage::valid_selection(tasks, selected);
        self.view = view.clone();
        self.needs_migration = false;

        Ok(())
    }
}

// Layout from the last draw, which `ui::draw` writes so that the next key or click acts on
// what is on screen.
//
// `scroll` is the first task-list row shown. Input may move it; drawing clamps it, and
// scrolls to the selection or inline input when that is off screen or `reveal_selection`
// asks, then clears that request.
pub(crate) struct ViewportState {
    pub(crate) scroll: usize,
    pub(crate) reveal_selection: bool,
    // The task index on each visual row of the task list, for paging and clicks; an inline
    // add row has none.
    pub(crate) task_index_by_row: Vec<Option<usize>>,
    // Parallel to `task_index_by_row`: each row's link cells, as columns from the list's left
    // edge, and where they lead.
    pub(crate) link_targets_by_row: Vec<Vec<(Range<u16>, String)>>,
    // The list rows that fit, for paging.
    pub(crate) height: u16,
    // Clickable tab regions.
    pub(crate) tab_targets: Vec<(Rect, SectionView)>,
    // The first visible tab when they overflow; kept between draws so tabs don't slide.
    pub(crate) tab_scroll: usize,
    pub(crate) templates: TemplateViewport,
    pub(crate) finder: FinderViewport,
}

pub struct App {
    pub tasks: Vec<Task>,
    // Lowercase keys of the named section tabs in display order; see `reconcile_section_order`.
    pub section_order: Vec<String>,
    // Saved separately in templates.json, in the template picker's order.
    pub templates: Vec<Template>,
    pub list: ListState,
    pub mode: Mode,
    pub wrap: bool,
    pub status_messages: bool,
    pub status_message_duration: Duration,
    pub show_help_hint: bool,
    pub border_style: BorderStyle,
    pub task_markers: TaskMarkerStyle,
    pub appearance: crate::styles::Appearance,
    pub status_message: Option<StatusMessage>,
    pub view: SectionView,
    // Whether task rows end with each task's age (`b`). Session-only display state: never
    // saved, and not part of undo.
    pub show_ages: bool,

    pub(crate) viewport: ViewportState,

    // A Vim-style count typed before a motion, with when its last digit was typed; transient
    // and never saved.
    pending_count: Option<(usize, Instant)>,
    // Set by `s` / Alt+S, with when it was typed: the next key picks a tab by number.
    // Transient and never saved.
    pending_section_jump: Option<Instant>,
    section_suggestions: Option<SectionSuggestions>,
    task_register: Option<String>,
    // Where navigation stood before the latest jump: a tab switch, a first/last-task or search
    // jump, or a change that moved the view. Session-only: never saved, and not part of undo.
    previous_position: Option<Position>,
    history: VecDeque<HistoryEntry>,
    redo_history: VecDeque<HistoryEntry>,
    persisted: Persisted,
}

impl App {
    pub fn new(tasks: Vec<Task>) -> Self {
        let selected = (!tasks.is_empty()).then_some(0);
        // Without a saved order, tabs start alphabetically, as they were before orders were
        // saved.
        let mut section_order = reconcile_section_order(&[], &tasks);
        section_order.sort();

        Self {
            tasks,
            section_order,
            templates: Vec::new(),
            list: ListState::default().with_selected(selected),
            mode: Mode::Normal,
            wrap: true,
            status_messages: true,
            status_message_duration: crate::status_message::DEFAULT_DURATION,
            show_help_hint: true,
            border_style: BorderStyle::default(),
            task_markers: TaskMarkerStyle::default(),
            appearance: crate::styles::Appearance::default(),
            status_message: None,
            view: SectionView::All,
            show_ages: false,
            viewport: ViewportState {
                scroll: 0,
                reveal_selection: true,
                task_index_by_row: Vec::new(),
                link_targets_by_row: Vec::new(),
                height: 0,
                tab_targets: Vec::new(),
                tab_scroll: 0,
                templates: TemplateViewport::default(),
                finder: FinderViewport::default(),
            },
            pending_count: None,
            pending_section_jump: None,
            section_suggestions: None,
            task_register: None,
            previous_position: None,
            history: VecDeque::new(),
            redo_history: VecDeque::new(),
            persisted: Persisted {
                selected,
                view: SectionView::All,
                needs_migration: false,
            },
        }
    }

    pub fn from_checklist_document(document: crate::storage::ChecklistDocument) -> Self {
        let mut app = Self::new(document.tasks);
        app.section_order = document.section_order;
        app.list.select(document.selected);
        app.view = SectionView::from_saved_key(document.active_view);
        app.persisted = Persisted {
            selected: document.selected,
            view: app.view.clone(),
            needs_migration: document.needs_migration,
        };

        if !app.section_tabs().iter().any(|(view, _)| *view == app.view) {
            app.view = SectionView::All;
        }

        app.reconcile_active_view();

        app
    }

    // Writes the complete checklist when the selection or active view differs from what
    // tasks.json holds, or when the file was loaded from an older schema. Mutations save
    // themselves; this catches navigation and migration on a clean exit.
    pub fn persist_navigation_if_needed(&mut self, storage: &Storage) -> Result<()> {
        // Temporary search and section-picker focus is never saved.
        let (selected, view) = match &self.mode {
            Mode::Searching { original, .. } => (*original, self.view.clone()),
            Mode::PickingSectionTab { original, .. } => (original.selected, original.view.clone()),
            _ => (self.list.selected(), self.view.clone()),
        };

        let selected = crate::storage::valid_selection(&self.tasks, selected);

        if self.persisted.needs_migration
            || selected != self.persisted.selected
            || view != self.persisted.view
        {
            self.persisted
                .save(storage, &self.tasks, &self.section_order, selected, &view)?;
        }

        Ok(())
    }

    pub fn section_tabs(&self) -> Vec<(SectionView, String)> {
        section_tabs_of(&self.tasks, &self.section_order)
    }

    // Whether the task at `index` belongs to the active view, whether or not it is on screen.
    pub fn task_in_active_view(&self, index: usize) -> bool {
        view_includes_task(&self.view, &self.tasks[index])
    }

    // Indices into `tasks` of the tasks in the active view, in list order.
    fn active_view_task_indices(&self) -> Vec<usize> {
        (0..self.tasks.len())
            .filter(|&index| self.task_in_active_view(index))
            .collect()
    }

    // What a task's row shows, and so what search matches: only the body inside a section tab,
    // where every task shares the prefix, with links as their titles or shortened URLs and
    // emphasis markers removed.
    pub(crate) fn display_text(&self, index: usize) -> DisplayText {
        let with_section = !matches!(self.view, SectionView::Named(_));

        task_display_text(&self.tasks[index], with_section)
    }

    // Keep a loaded view valid; see `model::reconcile_active_view`.
    fn reconcile_active_view(&mut self) {
        self.view = crate::model::reconcile_active_view(
            &self.tasks,
            &self.section_order,
            &self.view,
            self.list.selected(),
        );
    }

    fn position(&self) -> Position {
        Position::new(self.view.clone(), &self.tasks, self.list.selected())
    }

    // Remember `from` for `'` once a jump has moved away from it. A jump that went nowhere,
    // such as `h` with a single tab, keeps the position remembered before it.
    fn record_jump(&mut self, from: Position) {
        if self.position() != from {
            self.previous_position = Some(from);
        }
    }

    // `'` swaps the current position with the remembered one, so pressing it again returns.
    fn return_to_previous_position(&mut self) {
        let Some(target) = self.previous_position.clone() else {
            self.show_routine_message("No previous position");

            return;
        };

        let tab_exists = target.view == SectionView::All
            || self
                .section_tabs()
                .iter()
                .any(|(view, _)| *view == target.view);

        if !tab_exists {
            self.previous_position = None;
            self.show_routine_message("Previous section no longer exists");

            return;
        }

        let from = self.position();
        self.select_tab(target.view);

        // A task deleted or moved out of the tab since leaves `select_tab`'s choice.
        if let Some(index) = target
            .task
            .and_then(|id| self.tasks.iter().position(|task| task.id == id))
            && self.task_in_active_view(index)
        {
            self.list.select(Some(index));
        }

        self.previous_position = Some(from);
    }

    // Shows the tab for `view`. The selection stays when its task is in that tab and otherwise
    // moves to the tab's first unfinished task, skipping past any completed ones, or to its
    // first task when all are completed. Previews in the section picker call this too, so it
    // does not record a jump itself.
    pub fn select_tab(&mut self, view: SectionView) {
        self.view = view;

        let selection_in_view = self
            .list
            .selected()
            .is_some_and(|index| index < self.tasks.len() && self.task_in_active_view(index));

        if !selection_in_view {
            let indices = self.active_view_task_indices();
            let first_unfinished = indices
                .iter()
                .copied()
                .find(|&index| self.tasks[index].status != TaskStatus::Completed);

            self.list
                .select(first_unfinished.or(indices.first().copied()));
        }

        self.viewport.reveal_selection = true;
    }

    fn cycle_tab(&mut self, forward: bool, count: Option<usize>) {
        let tabs = self.section_tabs();

        if tabs.is_empty() {
            self.show_routine_message("No sections yet (start a task with \"Name: \")");

            return;
        }

        let current = tabs
            .iter()
            .position(|(view, _)| *view == self.view)
            .unwrap_or(0);

        // Like `move_task_selection`, a counted motion stops at the ends; a plain motion wraps
        // around.
        let last = tabs.len() - 1;
        let next = match (count, forward) {
            (Some(count), true) => current.saturating_add(count).min(last),
            (Some(count), false) => current.saturating_sub(count),
            (None, true) if current == last => 0,
            (None, true) => current + 1,
            (None, false) if current == 0 => last,
            (None, false) => current - 1,
        };

        let from = self.position();
        self.select_tab(tabs[next].0.clone());
        self.record_jump(from);
    }

    // `s1` through `s9` pick the first nine tabs in display order and `s0` the tenth.
    fn jump_to_tab(&mut self, digit: char) {
        let position = match digit.to_digit(10) {
            Some(0) => 9,
            Some(number) => number as usize - 1,
            None => return,
        };

        if let Some((view, _)) = self.section_tabs().get(position) {
            let from = self.position();
            self.select_tab(view.clone());
            self.record_jump(from);
        }
    }

    // Section tabs whose names fuzzy-match `query`, best first. Equal scores, and an empty
    // query, keep the tab order. [-] is found as "unsectioned", and [*] is never a match.
    fn matching_section_tabs(&self, query: &str) -> Vec<SectionView> {
        let candidates: Vec<(SectionView, String)> = self
            .section_tabs()
            .into_iter()
            .filter_map(|(view, label)| match view {
                SectionView::All => None,
                SectionView::Unsectioned => Some((view, UNSECTIONED_NAME.to_owned())),
                SectionView::Named(_) => Some((view, label)),
            })
            .collect();

        let names: Vec<&str> = candidates.iter().map(|(_, name)| name.as_str()).collect();

        crate::search::fuzzy_rank(query, &names)
            .into_iter()
            .map(|index| candidates[index].0.clone())
            .collect()
    }

    // Open the section picker without moving: the current tab and selection stay as they are
    // until the query or Tab picks another tab.
    fn start_section_picker(&mut self) {
        if self.section_tabs().is_empty() {
            self.show_routine_message("No sections yet (start a task with \"Name: \")");

            return;
        }

        let original = NavigationCheckpoint {
            view: self.view.clone(),
            selected: self.list.selected(),
            scroll: self.viewport.scroll,
            tab_scroll: self.viewport.tab_scroll,
            reveal_selection: self.viewport.reveal_selection,
        };

        self.mode = Mode::PickingSectionTab {
            input: TextInput::default(),
            matches: self.matching_section_tabs(""),
            matched_query: String::new(),
            original,
        };
    }

    // After the picker's query changes, rank the sections again and preview the best match.
    // Cursor moves leave the query, and so the focused match, alone. With no matches, the
    // last preview stays on screen.
    fn refresh_section_picker(&mut self) {
        let Mode::PickingSectionTab {
            input,
            matched_query,
            ..
        } = &self.mode
        else {
            return;
        };

        if input.text() == matched_query {
            return;
        }

        let query = input.text().to_owned();
        let found = self.matching_section_tabs(&query);
        let best = found.first().cloned();

        if let Mode::PickingSectionTab {
            matches,
            matched_query,
            ..
        } = &mut self.mode
        {
            *matches = found;
            *matched_query = query;
        }

        if let Some(best) = best {
            self.select_tab(best);
        }
    }

    // The focused match is the previewed tab. When that isn't a match (the picker opened on
    // [*]), stepping starts from the first or last match.
    fn cycle_section_match(&mut self, forward: bool) {
        let Mode::PickingSectionTab { matches, .. } = &self.mode else {
            return;
        };

        if matches.is_empty() {
            return;
        }

        let count = matches.len();
        let current = matches.iter().position(|view| *view == self.view);

        let next = match (current, forward) {
            (Some(current), true) => (current + 1) % count,
            (Some(current), false) => (current + count - 1) % count,
            (None, true) => 0,
            (None, false) => count - 1,
        };

        let view = matches[next].clone();
        self.select_tab(view);
    }

    // Accepting keeps the previewed tab, saved on a clean exit like any other navigation.
    // Cancelling restores the view, selection, and scrolling from before the picker opened.
    fn finish_section_picker(&mut self, accept: bool) {
        let Mode::PickingSectionTab { original, .. } =
            std::mem::replace(&mut self.mode, Mode::Normal)
        else {
            return;
        };

        if accept {
            let from = Position::new(original.view, &self.tasks, original.selected);
            self.record_jump(from);

            return;
        }

        self.view = original.view;
        self.list.select(original.selected);
        self.viewport.scroll = original.scroll;
        self.viewport.tab_scroll = original.tab_scroll;
        self.viewport.reveal_selection = original.reveal_selection;
    }

    // Open the move picker for the selected task. Nothing changes until a target is accepted.
    fn start_task_move(&mut self) {
        let Some(index) = self.list.selected() else {
            return;
        };

        self.mode = Mode::MovingTask(TaskMove {
            index,
            input: TextInput::default(),
            targets: self.task_move_targets(index, ""),
            focused: 0,
            matched_query: String::new(),
        });
    }

    // Where the task at `index` can move for `query`: fuzzy-matching sections other than its
    // own, best first, then the typed name when it is a valid name no section has yet. A
    // section named exactly (in any case) comes first. [-] is offered to any sectioned task,
    // even when no task is unsectioned yet.
    fn task_move_targets(&self, index: usize, query: &str) -> Vec<MoveTarget> {
        let own_view = match &self.tasks[index].section {
            Some(section) => SectionView::Named(section.to_lowercase()),
            None => SectionView::Unsectioned,
        };

        let mut candidates = vec![(SectionView::Unsectioned, UNSECTIONED_NAME.to_owned())];

        for (view, label) in self.section_tabs() {
            if matches!(view, SectionView::Named(_)) {
                candidates.push((view, label));
            }
        }

        candidates.retain(|(view, _)| *view != own_view);

        let query = query.trim();
        let names: Vec<&str> = candidates.iter().map(|(_, name)| name.as_str()).collect();
        let mut ranked = crate::search::fuzzy_rank(query, &names);

        let exact = ranked
            .iter()
            .position(|&found| candidates[found].1.to_lowercase() == query.to_lowercase());

        if let Some(position) = exact {
            let found = ranked.remove(position);
            ranked.insert(0, found);
        }

        let mut targets: Vec<MoveTarget> = ranked
            .into_iter()
            .map(|found| {
                let (view, name) = candidates[found].clone();
                MoveTarget::Existing { view, name }
            })
            .collect();

        // `section_order` lists exactly the keys that tasks use, the task's own included.
        if !invalid_section_name(query) && !self.section_order.contains(&query.to_lowercase()) {
            targets.push(MoveTarget::New(query.to_owned()));
        }

        targets
    }

    // After the move picker's query changes, find the targets again and focus the best one.
    // Cursor moves leave the query, and so the focus, alone.
    fn refresh_task_move(&mut self) {
        let Mode::MovingTask(picker) = &self.mode else {
            return;
        };

        if picker.input.text() == picker.matched_query {
            return;
        }

        let query = picker.input.text().to_owned();
        let targets = self.task_move_targets(picker.index, &query);

        if let Mode::MovingTask(picker) = &mut self.mode {
            picker.targets = targets;
            picker.focused = 0;
            picker.matched_query = query;
        }
    }

    // Enter in the move picker: an existing section takes the task at once, and a new one
    // asks first.
    fn accept_task_move(&mut self, storage: &Storage) -> Result<()> {
        let Mode::MovingTask(picker) = &self.mode else {
            return Ok(());
        };

        let index = picker.index;

        match picker.targets.get(picker.focused).cloned() {
            Some(MoveTarget::Existing { view, name }) => {
                self.move_task_to_section(index, view, &name, storage)?;
            }
            Some(MoveTarget::New(_)) => {
                if let Mode::MovingTask(picker) = std::mem::replace(&mut self.mode, Mode::Normal) {
                    self.mode = Mode::ConfirmNewSection(picker);
                }
            }
            // Nothing matches, so the query can't be a new name either; say why.
            None => {
                let query = picker.input.text().trim();

                if query.is_empty() {
                    self.show_important_message("Type a section name");
                } else if invalid_section_name(query) {
                    self.show_important_message("Section names are one word without colons");
                }
            }
        }

        Ok(())
    }

    fn handle_confirm_new_section_key(&mut self, key: KeyEvent, storage: &Storage) -> Result<()> {
        match key.code {
            KeyCode::Enter => {
                let Mode::ConfirmNewSection(picker) = &self.mode else {
                    return Ok(());
                };

                let Some(MoveTarget::New(name)) = picker.targets.get(picker.focused).cloned()
                else {
                    return Ok(());
                };

                let index = picker.index;
                let view = SectionView::Named(name.to_lowercase());
                self.move_task_to_section(index, view, &name, storage)?;
            }
            KeyCode::Esc => {
                if let Mode::ConfirmNewSection(picker) =
                    std::mem::replace(&mut self.mode, Mode::Normal)
                {
                    self.mode = Mode::MovingTask(picker);
                }
            }
            _ => {}
        }

        Ok(())
    }

    // Give the task at `index` the section `view` names (`name` spells a named one), put it
    // last in that section, and follow it to that tab. The task keeps its identity. It goes
    // right after the section's last task, or to the end of the list when the section has no
    // tasks yet, as a new section's tab joins at the end.
    fn move_task_to_section(
        &mut self,
        index: usize,
        view: SectionView,
        name: &str,
        storage: &Storage,
    ) -> Result<()> {
        let section = match view {
            SectionView::Named(_) => Some(name.to_owned()),
            SectionView::Unsectioned | SectionView::All => None,
        };

        let mut tasks = self.tasks.clone();
        let mut task = tasks.remove(index);
        task.section = section;

        let destination = match tasks
            .iter()
            .rposition(|other| view_includes_task(&view, other))
        {
            Some(last) => last + 1,
            None => tasks.len(),
        };
        tasks.insert(destination, task);

        self.commit_checklist_change(
            tasks,
            self.section_order.clone(),
            view,
            Some(destination),
            format!("move task to {name}"),
            storage,
        )?;

        self.mode = Mode::Normal;
        self.show_routine_message(format!("Moved to {name}"));

        Ok(())
    }

    // Move the current section tab `count` places. [*] and [-] stay where they are, and the
    // ends do not wrap around.
    fn move_section_tab(&mut self, right: bool, count: usize, storage: &Storage) -> Result<()> {
        let SectionView::Named(key) = &self.view else {
            return Ok(());
        };

        let Some(position) = self.section_order.iter().position(|named| named == key) else {
            return Ok(());
        };

        let target = if right {
            position
                .saturating_add(count)
                .min(self.section_order.len() - 1)
        } else {
            position.saturating_sub(count)
        };

        if target == position {
            return Ok(());
        }

        // One remove/insert keeps a counted move to a single save and undo step.
        let mut section_order = self.section_order.clone();
        let moved = section_order.remove(position);
        section_order.insert(target, moved);

        // Only the tab order changes; the tasks and their order in [*] stay as they are.
        self.commit_checklist_change(
            self.tasks.clone(),
            section_order,
            self.view.clone(),
            self.list.selected(),
            "move section",
            storage,
        )
    }

    fn section_labels(&self) -> Vec<String> {
        self.section_tabs()
            .into_iter()
            .filter(|(view, _)| matches!(view, SectionView::Named(_)))
            .map(|(_, label)| label)
            .collect()
    }

    // The input typed so far when it can still become a section: one word, cursor at the end.
    fn section_suggestion_prefix(&self) -> Option<&str> {
        let (Mode::Adding(input, _) | Mode::Editing { input, .. }) = &self.mode else {
            return None;
        };

        let text = input.text();
        let one_word = !text.contains(char::is_whitespace) && !text.contains(':');

        (one_word && input.cursor() == text.len()).then_some(text)
    }

    fn cycle_section_suggestion(&mut self, forward: bool) {
        if let Some(suggestions) = &mut self.section_suggestions {
            let count = suggestions.labels.len();

            suggestions.current = if forward {
                (suggestions.current + 1) % count
            } else {
                (suggestions.current + count - 1) % count
            };

            return;
        }

        let Some(prefix) = self.section_suggestion_prefix() else {
            return;
        };

        let prefix = prefix.to_lowercase();
        let all = self.section_labels();

        let labels: Vec<String> = all
            .iter()
            .filter(|label| label.to_lowercase().starts_with(&prefix))
            .cloned()
            .collect();

        if labels.is_empty() {
            if all.is_empty() {
                self.show_routine_message("No sections yet (start a task with \"Name: \")");
            } else {
                self.show_routine_message("No matching sections");
            }

            return;
        }

        let current = if forward { 0 } else { labels.len() - 1 };
        self.section_suggestions = Some(SectionSuggestions { labels, current });
    }

    // Replace the partial word with the chosen section, ready for the task text.
    fn accept_section_suggestion(&mut self) {
        let Some(suggestions) = self.section_suggestions.take() else {
            return;
        };

        if let Mode::Adding(input, _) | Mode::Editing { input, .. } = &mut self.mode {
            let label = &suggestions.labels[suggestions.current];
            *input = format!("{label}: ").into();
        }
    }

    // The dim text drawn after the cursor: the rest of the suggested "Section: ".
    pub fn section_suggestion_suffix(&self) -> Option<String> {
        let suggestions = self.section_suggestions.as_ref()?;
        let label = &suggestions.labels[suggestions.current];
        let typed = self
            .section_suggestion_prefix()
            .unwrap_or("")
            .to_lowercase();

        let start = label
            .char_indices()
            .map(|(index, _)| index)
            .chain([label.len()])
            .find(|&index| label[..index].to_lowercase() == typed)
            .unwrap_or(0);

        Some(format!("{}: ", &label[start..]))
    }

    // Moves the selection to the next or previous task in the active view.
    pub fn move_task_selection(&mut self, forward: bool, count: Option<usize>) {
        let view_tasks = self.active_view_task_indices();

        if view_tasks.is_empty() {
            return;
        }

        // Positions within the active view's tasks; in [*] they equal task indices.
        let last = view_tasks.len() - 1;
        let current = self
            .list
            .selected()
            .and_then(|selected| view_tasks.iter().position(|&index| index == selected))
            .unwrap_or(0);

        // Like Vim, a counted motion stops at the ends; a plain motion wraps around.
        let next = match (count, forward) {
            (Some(count), true) => current.saturating_add(count).min(last),
            (Some(count), false) => current.saturating_sub(count),
            (None, true) if current == last => 0,
            (None, true) => current + 1,
            (None, false) if current == 0 => last,
            (None, false) => current - 1,
        };

        self.list.select(Some(view_tasks[next]));
        self.viewport.reveal_selection = true;
    }

    pub fn insertion_index(&self, placement: AddPlacement) -> usize {
        match placement {
            AddPlacement::End => self.tasks.len(),
            AddPlacement::Below => self
                .list
                .selected()
                .map_or(self.tasks.len(), |index| index + 1),
            AddPlacement::Above => self.list.selected().unwrap_or(self.tasks.len()),
        }
    }

    fn insert_task(
        &mut self,
        text: String,
        placement: AddPlacement,
        label: &str,
        storage: &Storage,
    ) -> Result<()> {
        let index = self.insertion_index(placement);
        let mut tasks = self.tasks.clone();
        tasks.insert(index, Task::new(text));

        self.commit_task_change(tasks, Some(index), label, storage)
    }

    // Moves the selection and the view by `rows` visual rows: a full viewport for Page Up/Down,
    // half of one for Ctrl+U/D.
    fn move_selection_by_rows(&mut self, forward: bool, rows: usize) {
        let view_tasks = self.active_view_task_indices();

        if view_tasks.is_empty() {
            return;
        }

        let position = |task: usize| view_tasks.iter().position(|&index| index == task);
        let last = view_tasks.len() - 1;
        let current = self.list.selected().unwrap_or(view_tasks[0]);
        let current_position = position(current).unwrap_or(0);

        let start = self
            .viewport
            .task_index_by_row
            .iter()
            .position(|&task| task == Some(current))
            .unwrap_or(0);

        // Anchor within a tall task when its beginning has scrolled offscreen.
        let anchor =
            if self.viewport.task_index_by_row.get(self.viewport.scroll) == Some(&Some(current)) {
                self.viewport.scroll
            } else {
                start
            };

        // A very short (or not yet drawn) viewport still moves by at least one row.
        let rows = rows.max(1);

        let target = if forward {
            anchor.saturating_add(rows)
        } else {
            anchor.saturating_sub(rows)
        };

        let candidate = self
            .viewport
            .task_index_by_row
            .get(target.min(self.viewport.task_index_by_row.len().saturating_sub(1)))
            .copied()
            .flatten()
            .and_then(position)
            .unwrap_or(current_position)
            .min(last);

        // A page landing in the same wrapped task must still make task-level progress.
        let next = if forward {
            candidate.max((current_position + 1).min(last))
        } else {
            candidate.min(current_position.saturating_sub(1))
        };

        if next != current_position {
            self.list.select(Some(view_tasks[next]));
            self.viewport.scroll = if forward {
                self.viewport.scroll.saturating_add(rows)
            } else {
                self.viewport.scroll.saturating_sub(rows)
            };
            self.viewport.reveal_selection = true;
        }
    }

    // Commits a change to the tasks that keeps the current section order and tab as proposed;
    // see `commit_checklist_change`.
    fn commit_task_change(
        &mut self,
        tasks: Vec<Task>,
        selected: Option<usize>,
        label: impl Into<String>,
        storage: &Storage,
    ) -> Result<()> {
        let section_order = self.section_order.clone();
        let view = self.view.clone();

        self.commit_checklist_change(tasks, section_order, view, selected, label, storage)
    }

    // Saves a proposed checklist, then makes it current and records one undo step. The section
    // order and view are reconciled with `tasks` first, so new sections join at the end and the
    // saved tab is the one shown. `view` is the tab the change switches to (e.g. [*] once a tab
    // empties).
    //
    // Memory changes only after a successful save. Any save error exits the event loop; after
    // a post-replacement error, the next run reloads the file already on disk.
    fn commit_checklist_change(
        &mut self,
        tasks: Vec<Task>,
        section_order: Vec<String>,
        view: SectionView,
        selected: Option<usize>,
        label: impl Into<String>,
        storage: &Storage,
    ) -> Result<()> {
        let section_order = reconcile_section_order(&section_order, &tasks);
        let view = reconcile_active_view(&tasks, &section_order, &view, selected);

        self.persisted
            .save(storage, &tasks, &section_order, selected, &view)?;

        let previous_tasks = std::mem::replace(&mut self.tasks, tasks);
        let previous_order = std::mem::replace(&mut self.section_order, section_order);
        let previous_selected = self.list.selected();
        let previous_view = std::mem::replace(&mut self.view, view);
        self.list.select(selected);
        self.viewport.reveal_selection = true;

        // A change that moves to another tab is a jump that `'` can return from.
        if previous_view != self.view {
            let from = Position::new(previous_view.clone(), &previous_tasks, previous_selected);
            self.previous_position = Some(from);
        }

        if self.history.len() == HISTORY_LIMIT {
            self.history.pop_front();
        }

        self.history.push_back(HistoryEntry {
            tasks: previous_tasks,
            section_order: previous_order,
            selected: previous_selected,
            view: previous_view,
            resulting_view: self.view.clone(),
            label: label.into(),
        });
        self.redo_history.clear();

        Ok(())
    }

    #[cfg(test)]
    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    #[cfg(test)]
    pub fn can_redo(&self) -> bool {
        !self.redo_history.is_empty()
    }

    pub fn section_jump_pending(&self) -> bool {
        self.section_jump_expires_in(Instant::now()).is_some()
    }

    // How long a pending `s` prefix has left, so the event loop can redraw without its hint.
    pub fn section_jump_expires_in(&self, now: Instant) -> Option<Duration> {
        let typed_at = self.pending_section_jump?;
        let remaining = PREFIX_TIMEOUT.saturating_sub(now.saturating_duration_since(typed_at));

        (!remaining.is_zero()).then_some(remaining)
    }

    pub fn search_query(&self) -> Option<&str> {
        match &self.mode {
            Mode::Searching { input, .. } => Some(input.text()),
            _ => None,
        }
    }

    fn start_search(&mut self) {
        self.mode = Mode::Searching {
            input: TextInput::default(),
            original: self.list.selected(),
        };
        self.list.select(None);
        self.viewport.reveal_selection = true;
    }

    // Refocuses search from its anchor, but only when the query changed: cursor moves, Tab,
    // and ignored keys keep whichever match is focused.
    fn refresh_search(&mut self, previous_query: Option<&str>) {
        let Mode::Searching { input, original } = &self.mode else {
            return;
        };

        if previous_query == Some(input.text()) {
            return;
        }

        let anchor = original.unwrap_or(0).min(self.tasks.len());
        let selected = (anchor..self.tasks.len()).chain(0..anchor).find(|&index| {
            self.task_in_active_view(index)
                && crate::search::matches(&self.display_text(index).text, input.text())
        });
        self.list.select(selected);
        self.viewport.reveal_selection = true;
    }

    fn find_search_result(&self, query: &str, forward: bool) -> Option<usize> {
        let len = self.tasks.len();
        let matches = |&index: &usize| {
            self.task_in_active_view(index)
                && crate::search::matches(&self.display_text(index).text, query)
        };

        if forward {
            let start = self.list.selected().map_or(0, |index| index + 1);
            (start..len).chain(0..start).find(matches)
        } else {
            let end = self.list.selected().unwrap_or(len);
            (0..end).rev().chain((end..len).rev()).find(matches)
        }
    }

    fn search_next(&mut self, forward: bool) {
        if self.list.selected().is_none() {
            return;
        }

        let Some(query) = self.search_query() else {
            return;
        };

        let selected = self.find_search_result(query, forward);
        self.list.select(selected);
        self.viewport.reveal_selection = true;
    }

    fn finish_search(&mut self, accept: bool) {
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);

        if let Mode::Searching { original, .. } = mode {
            if accept {
                let from = Position::new(self.view.clone(), &self.tasks, original);
                self.record_jump(from);
            } else {
                self.list.select(original);
            }

            self.viewport.reveal_selection = true;
        }
    }

    fn undo(&mut self, storage: &Storage) -> Result<()> {
        self.restore_snapshot(storage, false)
    }

    fn redo(&mut self, storage: &Storage) -> Result<()> {
        self.restore_snapshot(storage, true)
    }

    fn restore_snapshot(&mut self, storage: &Storage, redo: bool) -> Result<()> {
        let source = if redo {
            &mut self.redo_history
        } else {
            &mut self.history
        };

        let Some(entry) = source.back() else {
            self.show_routine_message(if redo {
                "Nothing to redo"
            } else {
                "Nothing to undo"
            });

            return Ok(());
        };

        let selected = entry.selected.filter(|&index| index < entry.tasks.len());

        // Return to the snapshot's tab and selection only if the user hasn't switched tabs
        // since the change. Otherwise keep their tab ([*] if it no longer exists) and move
        // the selection into it, so a task from another tab cannot pull the view away.
        let (view, selected) = if self.view == entry.resulting_view {
            let view =
                reconcile_active_view(&entry.tasks, &entry.section_order, &entry.view, selected);

            (view, selected)
        } else {
            let view = reconcile_active_view(&entry.tasks, &entry.section_order, &self.view, None);

            let selected = selected
                .filter(|&index| view_includes_task(&view, &entry.tasks[index]))
                .or_else(|| {
                    entry
                        .tasks
                        .iter()
                        .position(|task| view_includes_task(&view, task))
                });

            (view, selected)
        };

        self.persisted
            .save(storage, &entry.tasks, &entry.section_order, selected, &view)?;
        let entry = source.pop_back().unwrap();

        let verb = if redo { "Redid" } else { "Undid" };
        let message = format!("{verb}: {}", entry.label);

        let current_tasks = std::mem::replace(&mut self.tasks, entry.tasks);
        let current_order = std::mem::replace(&mut self.section_order, entry.section_order);
        let current_selected = self.list.selected();
        let current_view = std::mem::replace(&mut self.view, view);
        self.list.select(selected);
        self.viewport.reveal_selection = true;

        if current_view != self.view {
            let from = Position::new(current_view.clone(), &current_tasks, current_selected);
            self.previous_position = Some(from);
        }

        // No eviction is needed: mutations cap undo history and clear redo history, and undo
        // and redo only move one entry, so both together never exceed HISTORY_LIMIT.
        let destination = if redo {
            &mut self.history
        } else {
            &mut self.redo_history
        };

        // The label describes the same change in either direction, so it moves with it.
        destination.push_back(HistoryEntry {
            tasks: current_tasks,
            section_order: current_order,
            selected: current_selected,
            view: current_view,
            resulting_view: self.view.clone(),
            label: entry.label,
        });
        self.show_routine_message(message);

        Ok(())
    }

    fn toggle_completion(&mut self, index: usize, storage: &Storage) -> Result<()> {
        let (status, label) = match self.tasks[index].status {
            TaskStatus::Pending | TaskStatus::Carried => (TaskStatus::Completed, "complete task"),
            TaskStatus::Completed => (TaskStatus::Pending, "uncomplete task"),
        };

        let mut tasks = self.tasks.clone();
        tasks[index].status = status;

        // The task stays in place, so do not force the viewport to scroll to it.
        self.commit_task_change(tasks, Some(index), label, storage)?;
        self.viewport.reveal_selection = false;

        Ok(())
    }

    fn toggle_carryover(&mut self, storage: &Storage) -> Result<()> {
        let Some(index) = self.list.selected() else {
            return Ok(());
        };

        let (status, label) = match self.tasks[index].status {
            TaskStatus::Pending => (TaskStatus::Carried, "mark carryover"),
            TaskStatus::Carried => (TaskStatus::Pending, "unmark carryover"),
            TaskStatus::Completed => {
                self.show_routine_message("Completed tasks can't be carried");

                return Ok(());
            }
        };

        let mut tasks = self.tasks.clone();
        tasks[index].status = status;

        self.commit_task_change(tasks, Some(index), label, storage)
    }

    fn clear_non_carried(&mut self, storage: &Storage) -> Result<()> {
        // Pending and completed tasks in the current tab are cleared; carried tasks and other
        // tabs are untouched.
        let survivors: Vec<usize> = (0..self.tasks.len())
            .filter(|&index| {
                !self.task_in_active_view(index) || self.tasks[index].status == TaskStatus::Carried
            })
            .collect();
        let removed = self.tasks.len() - survivors.len();

        if removed == 0 {
            return Ok(());
        }

        // Keep the closest surviving task in this tab, otherwise the closest anywhere.
        let anchor = self.list.selected().unwrap_or(0);
        let closest = |pool: &[usize]| {
            pool.iter()
                .copied()
                .min_by_key(|index| index.abs_diff(anchor))
        };

        let visible_survivors: Vec<usize> = survivors
            .iter()
            .copied()
            .filter(|&index| self.task_in_active_view(index))
            .collect();
        let kept = visible_survivors.len();
        let chosen = closest(&visible_survivors).or_else(|| closest(&survivors));
        let selected = chosen.and_then(|old| survivors.iter().position(|&index| index == old));

        let tasks = survivors
            .iter()
            .map(|&index| self.tasks[index].clone())
            .collect();
        let cleared = self.tasks_phrase(removed, "");

        // Emptying the current tab returns to [*].
        let view = if visible_survivors.is_empty() {
            SectionView::All
        } else {
            self.view.clone()
        };

        let section_order = self.section_order.clone();
        let label = format!("clear {cleared}");
        self.commit_checklist_change(tasks, section_order, view, selected, label, storage)?;

        if kept == 0 {
            self.show_routine_message(format!("Cleared {cleared}"));
        } else {
            self.show_routine_message(format!("Cleared {cleared}, kept {kept} carried"));
        }

        Ok(())
    }

    fn move_selected_task(&mut self, down: bool, count: usize, storage: &Storage) -> Result<()> {
        let Some(index) = self.list.selected() else {
            return Ok(());
        };

        // Count positions among the active view's tasks, then move to the passed task's slot.
        let visible = self.active_view_task_indices();

        let Some(position) = visible.iter().position(|&visible| visible == index) else {
            return Ok(());
        };

        let target_position = if down {
            position.saturating_add(count).min(visible.len() - 1)
        } else {
            position.saturating_sub(count)
        };

        if target_position == position {
            return Ok(());
        }

        let target = visible[target_position];

        // One remove/insert keeps a counted move to a single save and undo step.
        let mut tasks = self.tasks.clone();
        let task = tasks.remove(index);
        tasks.insert(target, task);

        self.commit_task_change(tasks, Some(target), "move task", storage)
    }

    fn clear_completed(&mut self, storage: &Storage) -> Result<()> {
        // Only the current tab's completed tasks are cleared; other tabs are untouched.
        let survivors: Vec<usize> = (0..self.tasks.len())
            .filter(|&index| {
                !self.task_in_active_view(index)
                    || self.tasks[index].status != TaskStatus::Completed
            })
            .collect();
        let removed = self.tasks.len() - survivors.len();

        if removed == 0 {
            let section = self.scope_label().map(|label| format!("{label} "));
            self.show_routine_message(format!("No completed {}tasks", section.unwrap_or_default()));

            return Ok(());
        }

        // Keep the selected task if it survives, otherwise the next survivor or the previous
        // one, preferring survivors in this tab.
        let anchor = self.list.selected().unwrap_or(0);
        let pick = |pool: &[usize]| {
            pool.iter()
                .copied()
                .find(|&index| index >= anchor)
                .or_else(|| pool.last().copied())
        };

        let visible_survivors: Vec<usize> = survivors
            .iter()
            .copied()
            .filter(|&index| self.task_in_active_view(index))
            .collect();
        let chosen = pick(&visible_survivors).or_else(|| pick(&survivors));
        let selected = chosen.and_then(|old| survivors.iter().position(|&index| index == old));

        let tasks = survivors
            .iter()
            .map(|&index| self.tasks[index].clone())
            .collect();
        let cleared = self.tasks_phrase(removed, "completed ");

        // Emptying the current tab returns to [*].
        let view = if visible_survivors.is_empty() {
            SectionView::All
        } else {
            self.view.clone()
        };

        let section_order = self.section_order.clone();
        let label = format!("clear {cleared}");
        self.commit_checklist_change(tasks, section_order, view, selected, label, storage)?;
        self.show_routine_message(format!("Cleared {cleared}"));

        Ok(())
    }

    // How the current tab is named in messages: its section label, "unsectioned", or
    // nothing in [*].
    pub fn scope_label(&self) -> Option<String> {
        match &self.view {
            SectionView::All => None,
            SectionView::Unsectioned => Some("unsectioned".to_owned()),
            SectionView::Named(_) => self
                .section_tabs()
                .into_iter()
                .find(|(view, _)| *view == self.view)
                .map(|(_, label)| label),
        }
    }

    // "2 completed Work tasks", "1 task", ...
    fn tasks_phrase(&self, count: usize, kind: &str) -> String {
        let section = self
            .scope_label()
            .map(|label| format!("{label} "))
            .unwrap_or_default();

        format!("{count} {kind}{section}{}", task_noun(count))
    }

    fn start_rename_section(&mut self) {
        if self.section_tabs().is_empty() {
            self.show_routine_message("No sections yet (start a task with \"Name: \")");

            return;
        }

        let (SectionView::Named(_), Some(label)) = (&self.view, self.scope_label()) else {
            self.show_routine_message("Switch to a section tab to rename it");

            return;
        };

        self.mode = Mode::RenamingSection {
            input: label.into(),
        };
    }

    // Why the typed name can't be used, if it can't. The tab's own name in another case is
    // fine: that only changes the spelling.
    pub fn rename_problem(&self) -> Option<&'static str> {
        let (Mode::RenamingSection { input }, SectionView::Named(current)) =
            (&self.mode, &self.view)
        else {
            return None;
        };

        let name = input.text().trim();

        if name.is_empty() {
            return Some("Type a section name");
        }

        if invalid_section_name(name) {
            return Some("Section names are one word without colons");
        }

        // `section_order` lists exactly the keys that tasks use.
        let key = name.to_lowercase();
        let taken = key != *current && self.section_order.contains(&key);

        taken.then_some("Section name already taken")
    }

    // Shown on every key while renaming, even with status messages off, because it explains
    // why Enter does nothing.
    fn explain_rename_problem(&mut self) {
        if let Some(problem) = self.rename_problem() {
            self.show_important_message(problem);
        }
    }

    // Give every task in the current section tab the new name, then follow it to its tab.
    fn rename_section(&mut self, name: &str, storage: &Storage) -> Result<()> {
        let SectionView::Named(old_key) = self.view.clone() else {
            return Ok(());
        };

        let old_label = self.scope_label().unwrap_or_default();
        let mut tasks = self.tasks.clone();
        let mut renamed = 0;

        for task in &mut tasks {
            if task.section_key().as_ref() == Some(&old_key) {
                task.section = Some(name.to_owned());
                renamed += 1;
            }
        }

        // The same spelling on every task is not a change.
        if tasks == self.tasks {
            return Ok(());
        }

        // The renamed section keeps its place among the tabs.
        let new_key = name.to_lowercase();

        let mut section_order = self.section_order.clone();

        if let Some(key) = section_order.iter_mut().find(|key| **key == old_key) {
            *key = new_key.clone();
        }

        // The new tab is saved with the renamed tasks; a failed save keeps the old one.
        self.commit_checklist_change(
            tasks,
            section_order,
            SectionView::Named(new_key),
            self.list.selected(),
            "rename section",
            storage,
        )?;

        self.show_routine_message(format!(
            "Renamed {old_label} to {name} ({renamed} {})",
            task_noun(renamed)
        ));

        Ok(())
    }

    fn cycle_theme(&mut self, forward: bool) {
        let theme = self.appearance.theme().cycle(forward);
        self.appearance.set_theme(theme);
        self.show_routine_message(format!("Theme: {}", theme.id()));
    }

    fn yank_task(&mut self) {
        if let Some(task) = self.list.selected().and_then(|index| self.tasks.get(index)) {
            self.task_register = Some(task.full_text());
            self.show_routine_message("Copied task");
        }
    }

    fn delete_task(&mut self, index: usize, label: &str, storage: &Storage) -> Result<()> {
        let visible = self.active_view_task_indices();
        let position = visible.iter().position(|&visible| visible == index);
        let mut tasks = self.tasks.clone();
        tasks.remove(index);

        // Prefer the next task in the active view, then the previous one. Later indices
        // shift down by one after the removal.
        let next = position.and_then(|position| visible.get(position + 1));
        let previous = position
            .and_then(|position| position.checked_sub(1))
            .map(|position| visible[position]);

        let visible_neighbor = next.map(|&next| next - 1).or(previous);

        // Deleting a tab's last task returns to [*].
        let view = if visible_neighbor.is_none() {
            SectionView::All
        } else {
            self.view.clone()
        };

        let selected =
            visible_neighbor.or_else(|| (!tasks.is_empty()).then(|| index.min(tasks.len() - 1)));

        let section_order = self.section_order.clone();
        self.commit_checklist_change(tasks, section_order, view, selected, label, storage)
    }

    fn paste_task(&mut self, placement: AddPlacement, storage: &Storage) -> Result<()> {
        let Some(text) = self.task_register.clone() else {
            self.show_routine_message("Nothing to paste");

            return Ok(());
        };

        self.insert_task(text, placement, "paste task", storage)
    }

    // Copies the active view's tasks to the system clipboard as a Markdown checklist.
    pub fn copy_list_to_clipboard(&mut self, output: &mut impl std::io::Write) {
        // Inside a tab, copy only what that tab shows.
        let visible: Vec<Task> = self
            .active_view_task_indices()
            .into_iter()
            .map(|index| self.tasks[index].clone())
            .collect();
        let contents = crate::export::markdown(&visible, true);

        self.send_to_clipboard(&contents, output);
    }

    // Copies the selected task's text, exactly as stored, to the system clipboard. Like its row,
    // it leaves out the section prefix inside that section's tab.
    pub fn copy_task_to_clipboard(&mut self, output: &mut impl std::io::Write) {
        let Some(task) = self.list.selected().and_then(|index| self.tasks.get(index)) else {
            self.show_routine_message("Nothing to copy");
            return;
        };
        let contents = match self.view {
            SectionView::Named(_) => task.text.clone(),
            SectionView::All | SectionView::Unsectioned => task.full_text(),
        };

        self.send_to_clipboard(&contents, output);
    }

    fn send_to_clipboard(&mut self, contents: &str, output: &mut impl std::io::Write) {
        match crate::export::write_osc52_clipboard_request(contents, output) {
            Ok(()) => self.show_routine_message("Copy sent to terminal"),
            // Failures are always reported, even when confirmations are disabled.
            Err(error) => self.show_important_message(format!("Copy failed: {error}")),
        }
    }

    // Opens every link in the selected task.
    fn open_task_links(&mut self) {
        let Some(index) = self.list.selected() else {
            return;
        };

        let urls: Vec<String> = self
            .display_text(index)
            .links
            .into_iter()
            .map(|link| link.url)
            .collect();

        if urls.is_empty() {
            self.show_routine_message("No link in task");
            return;
        }

        self.open_links(&urls);
    }

    // Hands each URL to the system opener. Success only means the opener started, hence
    // "Opening"; a failure stops before the remaining links.
    fn open_links(&mut self, urls: &[String]) {
        for url in urls {
            if let Err(error) = crate::markup::open(url) {
                self.show_important_message(format!("Could not open link: {error}"));
                return;
            }
        }

        if urls.len() == 1 {
            self.show_routine_message("Opening link");
        } else {
            self.show_routine_message(format!("Opening {} links", urls.len()));
        }
    }

    fn show_routine_message(&mut self, message: impl Into<String>) {
        if self.status_messages {
            self.show_important_message(message);
        }
    }

    // Errors and validation feedback ignore `status_messages`, but share the configured
    // lifetime with routine messages.
    fn show_important_message(&mut self, message: impl Into<String>) {
        self.status_message = Some(StatusMessage::new(message, self.status_message_duration));
    }

    pub fn handle_key(&mut self, key: KeyEvent, storage: &Storage) -> Result<bool> {
        let key = self.normalize_key(key);

        // With every key reported as an escape code, the terminal also sends Shift, Ctrl, Alt,
        // and lock keys pressed on their own. They only change how other keys read, so they
        // must not cancel a count, section jump, status message, or section suggestion.
        let modifier_only = matches!(
            key.code,
            KeyCode::Modifier(_) | KeyCode::CapsLock | KeyCode::NumLock | KeyCode::ScrollLock
        );

        // `b` shows ages while held: its press toggles them, and its release hides them where
        // the terminal reports releases. Elsewhere a second press hides them.
        if key.kind == KeyEventKind::Release && key.code == KeyCode::Char('b') {
            self.show_ages = false;
            return Ok(false);
        }

        if modifier_only
            || key.kind == KeyEventKind::Release
            || (key.kind == KeyEventKind::Repeat && !self.repeat_allowed(key))
        {
            return Ok(false);
        }

        self.status_message = None;

        // Every accepted key consumes a pending count, even shortcuts that ignore it. An
        // expired count is simply gone, so the key acts as if none was typed.
        let now = Instant::now();
        let count = self
            .pending_count
            .take()
            .filter(|(_, typed_at)| now.saturating_duration_since(*typed_at) < PREFIX_TIMEOUT)
            .map(|(count, _)| count);

        // After `s` / Alt+S, a digit picks a tab. Any other key only cancels the jump, so a
        // mistyped follow-up never runs its own, possibly destructive, shortcut. An expired
        // jump is forgotten, and the key runs normally.
        let section_jump = self.section_jump_expires_in(now).is_some();
        self.pending_section_jump = None;

        if section_jump {
            if let KeyCode::Char(digit @ '0'..='9') = key.code
                && key.modifiers.is_empty()
            {
                self.jump_to_tab(digit);
            }

            return Ok(false);
        }

        let previous_query = self.search_query().map(str::to_owned);
        let previous_filter = self.template_filter().map(str::to_owned);

        let quit = if self.handle_modified_key(key, storage)? {
            false
        } else {
            match self.mode {
                Mode::Normal => self.handle_normal_key(key, count, storage)?,
                Mode::Adding(_, _)
                | Mode::Editing { .. }
                | Mode::Searching { .. }
                | Mode::RenamingSection { .. }
                | Mode::PickingSectionTab { .. }
                | Mode::MovingTask(_) => {
                    self.handle_text_input_key(key, storage)?;
                    false
                }
                Mode::ConfirmClearNonCarried => {
                    self.handle_confirm_clear_non_carried_key(key, storage)?;
                    false
                }
                Mode::ConfirmNewSection(_) => {
                    self.handle_confirm_new_section_key(key, storage)?;
                    false
                }
                Mode::ConfirmPaste(_) => {
                    self.handle_confirm_paste_key(key, storage)?;
                    false
                }
                Mode::Help { .. } => {
                    self.handle_help_key(key);
                    false
                }
                Mode::Templates(_) => {
                    self.handle_templates_key(key, storage)?;
                    false
                }
                Mode::FindingTask(_) => {
                    self.handle_task_finder_key(key);
                    false
                }
            }
        };

        self.refresh_search(previous_query.as_deref());
        self.refresh_section_picker();
        self.refresh_task_move();
        self.refresh_template_filter(previous_filter.as_deref());
        self.refresh_task_finder();
        self.explain_rename_problem();
        self.explain_template_name_problem();

        Ok(quit)
    }

    fn normalize_key(&self, key: KeyEvent) -> KeyEvent {
        // Emacs-style aliases become the Normal-mode keys they mirror, so they share their
        // dispatch and repeat policy. The template list and editor take them the same way;
        // input modes keep ignoring these chords.
        let shortcuts = match &self.mode {
            Mode::Normal => true,
            Mode::Templates(picker) => picker.takes_shortcuts(),
            _ => false,
        };

        if shortcuts {
            let alias = match (key.modifiers, key.code) {
                (KeyModifiers::CONTROL, KeyCode::Char('o' | 'O')) => Some(KeyCode::Char('o')),
                (KeyModifiers::ALT, KeyCode::Char('e' | 'E')) => Some(KeyCode::Char('e')),
                (KeyModifiers::ALT, KeyCode::Char('g' | 'G')) => Some(KeyCode::Char('`')),
                (KeyModifiers::ALT, KeyCode::Char('i' | 'I')) => Some(KeyCode::Char('i')),
                (KeyModifiers::CONTROL, KeyCode::Char('v' | 'V')) => Some(KeyCode::PageDown),
                (KeyModifiers::ALT, KeyCode::Char('v' | 'V')) => Some(KeyCode::PageUp),
                // Org-mode's Alt+Up/Down move the task like K/J, counts included.
                (KeyModifiers::ALT, KeyCode::Up) => Some(KeyCode::Char('K')),
                (KeyModifiers::ALT, KeyCode::Down) => Some(KeyCode::Char('J')),
                _ => None,
            };

            if let Some(code) = alias {
                return KeyEvent {
                    code,
                    modifiers: KeyModifiers::NONE,
                    ..key
                };
            }
        }

        // Route cancellation through Esc, including its press/repeat policy.
        if self.mode != Mode::Normal
            && key.modifiers == KeyModifiers::CONTROL
            && matches!(key.code, KeyCode::Char('g' | 'G'))
        {
            KeyEvent {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
                ..key
            }
        } else if key.modifiers == KeyModifiers::CONTROL
            && matches!(key.code, KeyCode::Char('p' | 'P' | 'n' | 'N'))
        {
            // Ctrl+N/P step through whatever is selectable: tasks like Down/Up in Normal mode,
            // help lines, templates, and entries like Down/Up, and search results, picker
            // matches, or section suggestions like Tab/Shift+Tab.
            let next = matches!(key.code, KeyCode::Char('n' | 'N'));
            let line_based = matches!(
                self.mode,
                Mode::Normal | Mode::Help { .. } | Mode::Templates(_)
            );

            let code = match (line_based, next) {
                (true, true) => KeyCode::Down,
                (true, false) => KeyCode::Up,
                (false, true) => KeyCode::Tab,
                (false, false) => KeyCode::BackTab,
            };

            KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                ..key
            }
        } else if key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT) {
            // Some terminals report Shift+Tab as Tab with Shift rather than as BackTab.
            KeyEvent {
                code: KeyCode::BackTab,
                ..key
            }
        } else {
            key
        }
    }

    fn repeat_allowed(&self, key: KeyEvent) -> bool {
        match &self.mode {
            Mode::Normal if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) => {
                key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
            }
            // Alt+B/F switch tabs like h/l; Alt+P/N reorder sections and fire once per press.
            Mode::Normal if key.modifiers == KeyModifiers::ALT => {
                matches!(key.code, KeyCode::Char('b' | 'B' | 'f' | 'F'))
            }
            // Ctrl+D/U move half a page like Page Down/Up.
            Mode::Normal if key.modifiers == KeyModifiers::CONTROL => {
                matches!(key.code, KeyCode::Char('d' | 'D' | 'u' | 'U'))
            }
            Mode::Normal => {
                key.modifiers.is_empty()
                    && matches!(
                        key.code,
                        KeyCode::Char('j' | 'k' | 'h' | 'l')
                            | KeyCode::Up
                            | KeyCode::Down
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                    )
            }
            // Moving to or clearing the body and then the prefix takes distinct presses.
            Mode::Adding(input, _) | Mode::Editing { input, .. }
                if key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('a' | 'A' | 'u' | 'U'))
                    && input_section_name(input.text()).is_some() =>
            {
                false
            }
            // Stepping through search results, picker matches, or section suggestions repeats
            // like switching tabs in Normal mode; none of them commits anything.
            Mode::Adding(_, _)
            | Mode::Editing { .. }
            | Mode::Searching { .. }
            | Mode::PickingSectionTab { .. }
                if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) =>
            {
                true
            }
            Mode::MovingTask(_)
                if matches!(
                    key.code,
                    KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down
                ) =>
            {
                true
            }
            Mode::Adding(_, _)
            | Mode::Editing { .. }
            | Mode::Searching { .. }
            | Mode::RenamingSection { .. }
            | Mode::PickingSectionTab { .. }
            | Mode::MovingTask(_) => repeats_while_typing(key.code),
            Mode::ConfirmClearNonCarried | Mode::ConfirmNewSection(_) | Mode::ConfirmPaste(_) => {
                false
            }
            Mode::Templates(picker) => picker.repeat_allowed(key),
            Mode::FindingTask(finder) => finder.repeat_allowed(key),
            // Holding a scroll key keeps scrolling; `?` and Esc open or close once per press.
            Mode::Help { .. } => {
                key.modifiers.is_empty()
                    && matches!(
                        key.code,
                        KeyCode::Char('j' | 'k')
                            | KeyCode::Up
                            | KeyCode::Down
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                    )
            }
        }
    }

    // Every key held with Control, Alt, or Super ends here, listed or not, so the mode handlers
    // only see plain and Shift keys: an unlisted chord such as Ctrl+J does nothing rather than
    // acting as `j`. Returns false for keys without those modifiers.
    fn handle_modified_key(&mut self, key: KeyEvent, storage: &Storage) -> Result<bool> {
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Ok(false);
        }

        if self.mode == Mode::Normal {
            let half_page = usize::from(self.viewport.height / 2);

            // Alt+B/F switch sections the way they move between words in text inputs, where
            // Ctrl+D/U delete text instead of moving half a page.
            match (key.modifiers, key.code) {
                (KeyModifiers::ALT, KeyCode::Char('w' | 'W')) => self.yank_task(),
                (KeyModifiers::ALT, KeyCode::Char('b' | 'B')) => self.cycle_tab(false, None),
                (KeyModifiers::ALT, KeyCode::Char('f' | 'F')) => self.cycle_tab(true, None),
                (KeyModifiers::ALT, KeyCode::Char('p' | 'P')) => {
                    self.move_section_tab(false, 1, storage)?
                }
                (KeyModifiers::ALT, KeyCode::Char('n' | 'N')) => {
                    self.move_section_tab(true, 1, storage)?
                }
                (KeyModifiers::ALT, KeyCode::Char('s' | 'S')) => {
                    self.pending_section_jump = Some(Instant::now())
                }
                (KeyModifiers::CONTROL, KeyCode::Char('z' | 'Z')) => self.undo(storage)?,
                (KeyModifiers::CONTROL, KeyCode::Char('r' | 'R')) => self.redo(storage)?,
                (KeyModifiers::CONTROL, KeyCode::Char('y' | 'Y')) => {
                    self.paste_task(AddPlacement::Below, storage)?
                }
                (KeyModifiers::CONTROL, KeyCode::Char('f' | 'F' | 's' | 'S')) => {
                    self.start_search()
                }
                (KeyModifiers::CONTROL, KeyCode::Char('d' | 'D')) => {
                    self.move_selection_by_rows(true, half_page)
                }
                (KeyModifiers::CONTROL, KeyCode::Char('u' | 'U')) => {
                    self.move_selection_by_rows(false, half_page)
                }
                _ => {}
            }

            return Ok(true);
        }

        if let Mode::Templates(picker) = &self.mode
            && picker.takes_shortcuts()
        {
            if matches!(picker.focus, templates::TemplateFocus::Editing(_)) {
                self.handle_template_editor_chord(key, storage)?;
            }

            return Ok(true);
        }

        // The clear confirmation, the keyboard reference, and the template deletion
        // confirmation ignore modified keys.
        let task_input = matches!(self.mode, Mode::Adding(..) | Mode::Editing { .. });
        let Some(input) = self.mode.text_input_mut() else {
            return Ok(true);
        };

        match (key.modifiers, key.code) {
            (KeyModifiers::ALT, KeyCode::Char('b' | 'B')) => input.move_word_left(),
            (KeyModifiers::ALT, KeyCode::Char('f' | 'F')) => input.move_word_right(),
            (KeyModifiers::ALT, KeyCode::Char('d' | 'D')) => input.delete_word_after(),
            (KeyModifiers::ALT, KeyCode::Backspace) => input.delete_word_before(),
            (KeyModifiers::CONTROL, KeyCode::Char('a' | 'A')) => {
                if task_input && let Some(section) = input_section_name(input.text()) {
                    let original_cursor = input.cursor();
                    // Move over the separator space as a grapheme in case a mark joins it.
                    input.set_cursor(section.len() + 1);
                    input.move_right();
                    if original_cursor <= input.cursor() {
                        input.set_cursor(0);
                    }
                } else {
                    input.set_cursor(0);
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('e' | 'E')) => {
                input.set_cursor(input.text().len())
            }
            (KeyModifiers::CONTROL, KeyCode::Left) => input.move_word_left(),
            (KeyModifiers::CONTROL, KeyCode::Right) => input.move_word_right(),
            (KeyModifiers::CONTROL, KeyCode::Backspace | KeyCode::Char('w' | 'W')) => {
                input.delete_word_before()
            }
            (KeyModifiers::CONTROL, KeyCode::Char('b' | 'B')) => input.move_left(),
            (KeyModifiers::CONTROL, KeyCode::Char('f' | 'F')) => input.move_right(),
            (KeyModifiers::CONTROL, KeyCode::Char('d' | 'D')) => input.delete_after(),
            (KeyModifiers::CONTROL, KeyCode::Char('k' | 'K')) => input.delete_to_end(),
            (KeyModifiers::CONTROL, KeyCode::Char('u' | 'U')) => {
                if task_input && let Some(section) = input_section_name(input.text()) {
                    *input = if input_task_body(input.text()).is_empty() {
                        TextInput::default()
                    } else {
                        // Keep the name, colon, and first space, with the cursor at the end.
                        input.text()[..section.len() + 2].into()
                    };
                } else {
                    input.delete_to_start();
                }
            }
            // Windows reports AltGr text as Ctrl+Alt, which the backend cannot tell apart from
            // a literal Ctrl+Alt shortcut, so it is accepted as typed text in inputs only.
            (modifiers, KeyCode::Char(character))
                if cfg!(windows)
                    && modifiers.difference(KeyModifiers::SHIFT)
                        == (KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                input.insert(single_line_character(character).encode_utf8(&mut [0; 4]));
            }
            // Unlisted chords do nothing, so a pending suggestion stays.
            _ => return Ok(true),
        }

        // Every shortcut above edits the input or moves its cursor, so a pending suggestion
        // no longer fits and is dropped.
        self.section_suggestions = None;

        Ok(true)
    }

    fn handle_text_input_key(&mut self, key: KeyEvent, storage: &Storage) -> Result<()> {
        if matches!(self.mode, Mode::Searching { .. }) {
            if key.code == KeyCode::Esc {
                self.finish_search(false);
                return Ok(());
            }

            if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                self.search_next(key.code == KeyCode::Tab);

                return Ok(());
            }

            // With no match focused, Enter keeps search open so the query can be fixed; an
            // empty query has nothing to find and just cancels.
            if key.code == KeyCode::Enter {
                if self.search_query() == Some("") {
                    self.finish_search(false);
                } else if self.list.selected().is_some() {
                    self.finish_search(true);
                }

                return Ok(());
            }
        }

        if let Mode::PickingSectionTab { matches, .. } = &self.mode {
            // Other keys edit the query below, like any other input.
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    self.cycle_section_match(key.code == KeyCode::Tab);
                    return Ok(());
                }
                // Enter needs a focused match: none is focused when nothing matches, or
                // when the picker opened on [*] and no edit or Tab has moved yet.
                KeyCode::Enter => {
                    if matches.contains(&self.view) {
                        self.finish_section_picker(true);
                    }

                    return Ok(());
                }
                KeyCode::Esc => {
                    self.finish_section_picker(false);
                    return Ok(());
                }
                _ => {}
            }
        }

        if let Mode::MovingTask(picker) = &mut self.mode {
            // Other keys edit the query below, like any other input.
            let count = picker.targets.len();

            match key.code {
                KeyCode::Tab | KeyCode::Down => {
                    if count > 0 {
                        picker.focused = (picker.focused + 1) % count;
                    }

                    return Ok(());
                }
                KeyCode::BackTab | KeyCode::Up => {
                    if count > 0 {
                        picker.focused = (picker.focused + count - 1) % count;
                    }

                    return Ok(());
                }
                KeyCode::Enter => return self.accept_task_move(storage),
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    return Ok(());
                }
                _ => {}
            }
        }

        if matches!(self.mode, Mode::Adding(..) | Mode::Editing { .. }) {
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    self.cycle_section_suggestion(key.code == KeyCode::Tab);
                    return Ok(());
                }
                _ if self.section_suggestions.is_none() => {}
                KeyCode::Char(' ') | KeyCode::Enter => {
                    self.accept_section_suggestion();
                    return Ok(());
                }
                // Typing continues after the suggested section.
                KeyCode::Char(character) if !character.is_control() => {
                    self.accept_section_suggestion()
                }
                KeyCode::Backspace => {
                    self.section_suggestions = None;
                    return Ok(());
                }
                // These move the cursor off the end of the word or change the text after it.
                // Esc drops the suggestion too, then cancels the add or edit below like it
                // does without one.
                KeyCode::Delete
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Esc => self.section_suggestions = None,
                // Keys that do nothing while typing, such as Up or F1, keep the suggestion.
                _ => {}
            }
        }

        let Some(input) = self.mode.text_input_mut() else {
            unreachable!("text input mode");
        };

        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.viewport.reveal_selection = true;
            }
            KeyCode::Enter => self.submit_input(storage)?,
            code => edit_text_input(input, code),
        }

        Ok(())
    }

    // Enter in an add, edit, or rename input; search and the section picker handle their own
    // Enter above. An add or edit closes even when it changes nothing, but a rename stays open
    // until the name can be used.
    fn submit_input(&mut self, storage: &Storage) -> Result<()> {
        match &self.mode {
            Mode::Adding(input, placement) => {
                let placement = *placement;

                if let Some(text) = submitted_task_text(input) {
                    self.insert_task(text, placement, "add task", storage)?;
                }
            }
            Mode::Editing { index, input } => {
                let index = *index;

                // Editing re-reads the "Name: " syntax, so it can change the section.
                if let Some(text) = submitted_task_text(input) {
                    let (section, body) = parse_task_input(&text);

                    if self.tasks[index].section != section || self.tasks[index].text != body {
                        let mut tasks = self.tasks.clone();
                        tasks[index].section = section;
                        tasks[index].text = body;
                        self.commit_task_change(tasks, Some(index), "edit task", storage)?;
                    }
                }
            }
            // A taken or invalid name keeps the input open; the notice says why.
            Mode::RenamingSection { input } => {
                if self.rename_problem().is_some() {
                    return Ok(());
                }

                let name = input.text().trim().to_owned();
                self.rename_section(&name, storage)?;
            }
            Mode::Searching { .. }
            | Mode::PickingSectionTab { .. }
            | Mode::MovingTask(_)
            | Mode::Normal
            | Mode::ConfirmClearNonCarried
            | Mode::ConfirmNewSection(_)
            | Mode::ConfirmPaste(_)
            | Mode::Help { .. }
            | Mode::Templates(_)
            | Mode::FindingTask(_) => return Ok(()),
        }

        self.mode = Mode::Normal;
        self.viewport.reveal_selection = true;

        Ok(())
    }

    fn handle_confirm_clear_non_carried_key(
        &mut self,
        key: KeyEvent,
        storage: &Storage,
    ) -> Result<()> {
        match key.code {
            KeyCode::Enter => {
                self.clear_non_carried(storage)?;
                self.mode = Mode::Normal;
            }
            KeyCode::Esc => self.mode = Mode::Normal,
            _ => {}
        }

        Ok(())
    }

    fn handle_confirm_paste_key(&mut self, key: KeyEvent, storage: &Storage) -> Result<()> {
        if !matches!(
            key.code,
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('j' | 'J')
        ) {
            return Ok(());
        }

        let Mode::ConfirmPaste(pasted) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return Ok(());
        };

        match key.code {
            KeyCode::Enter => {
                // A paste while browsing goes below the selection, like `p`.
                let placement = pasted
                    .adding
                    .as_ref()
                    .map_or(AddPlacement::Below, |(_, placement)| *placement);
                let index = self.insertion_index(placement);
                let count = pasted.tasks.len();

                let mut tasks = self.tasks.clone();
                tasks.splice(index..index, pasted.tasks);

                self.section_suggestions = None;
                self.commit_task_change(tasks, Some(index), "paste tasks", storage)?;
                self.viewport.reveal_selection = true;
                self.show_routine_message(format!("Added {count} {}", task_noun(count)));
            }
            KeyCode::Esc => {
                if let Some((input, placement)) = pasted.adding {
                    self.mode = Mode::Adding(input, placement);
                }
            }
            // Join: the paste goes into the add prompt as one line, as it would without a list.
            _ => {
                let (input, placement) = pasted
                    .adding
                    .unwrap_or_else(|| (TextInput::default(), AddPlacement::Below));
                self.mode = Mode::Adding(input, placement);
                self.paste_into_input(&pasted.text);
            }
        }

        Ok(())
    }

    fn handle_help_key(&mut self, key: KeyEvent) {
        let Mode::Help { page, .. } = self.mode else {
            return;
        };

        // Paging keeps one line of the previous page in view for context.
        let page_step = page.saturating_sub(1).max(1);

        match key.code {
            // Closing leaves the checklist exactly as it was, so the selection is not revealed.
            KeyCode::Char('?') | KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down => self.scroll_help(true, 1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_help(false, 1),
            KeyCode::PageDown => self.scroll_help(true, page_step),
            KeyCode::PageUp => self.scroll_help(false, page_step),
            KeyCode::Home => self.scroll_help(false, usize::MAX),
            KeyCode::End => self.scroll_help(true, usize::MAX),
            _ => {}
        }
    }

    // Scrolls the keyboard reference without wrapping, within the bounds of its last draw.
    fn scroll_help(&mut self, down: bool, rows: usize) {
        let Mode::Help {
            scroll, max_scroll, ..
        } = &mut self.mode
        else {
            return;
        };

        *scroll = if down {
            scroll.saturating_add(rows).min(*max_scroll)
        } else {
            scroll.saturating_sub(rows)
        };
    }

    fn handle_normal_key(
        &mut self,
        key: KeyEvent,
        count: Option<usize>,
        storage: &Storage,
    ) -> Result<bool> {
        match key.code {
            // Like Vim, 1-9 start a count and 0 only continues one.
            KeyCode::Char(digit @ '0'..='9') if digit != '0' || count.is_some() => {
                let value = digit.to_digit(10).unwrap() as usize;
                let count = count.unwrap_or(0).saturating_mul(10).saturating_add(value);
                self.pending_count = Some((count, Instant::now()));
            }
            KeyCode::Char('/') => self.start_search(),
            KeyCode::Char('`') => self.start_section_picker(),
            KeyCode::Char('i') => self.open_templates(TemplateAction::Add),
            KeyCode::Char('I') => self.open_templates(TemplateAction::Replace),
            KeyCode::Char('f') => self.open_task_finder(),
            KeyCode::Char('\'') => self.return_to_previous_position(),
            // Terminals may report `?` with or without Shift; nothing else reaches here.
            KeyCode::Char('?') => {
                self.mode = Mode::Help {
                    scroll: 0,
                    max_scroll: 0,
                    page: 0,
                };
            }
            KeyCode::Char('t' | 'T')
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                self.cycle_theme(
                    key.code == KeyCode::Char('t') && !key.modifiers.contains(KeyModifiers::SHIFT),
                );
            }
            KeyCode::Char('y') => self.yank_task(),
            KeyCode::Char('p' | 'P') => {
                let above =
                    key.code == KeyCode::Char('P') || key.modifiers.contains(KeyModifiers::SHIFT);
                self.paste_task(
                    if above {
                        AddPlacement::Above
                    } else {
                        AddPlacement::Below
                    },
                    storage,
                )?;
            }
            KeyCode::Char('C') => self.copy_list_to_clipboard(&mut std::io::stdout().lock()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.copy_list_to_clipboard(&mut std::io::stdout().lock());
            }
            KeyCode::Char('c') => self.copy_task_to_clipboard(&mut std::io::stdout().lock()),
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Char('u') => self.undo(storage)?,
            KeyCode::Char('b') => self.show_ages = !self.show_ages,
            KeyCode::Char('w') => {
                self.wrap = !self.wrap;
                self.viewport.reveal_selection = true;
                self.show_routine_message(if self.wrap { "Wrap on" } else { "Wrap off" });
            }
            KeyCode::Char('M') => self.start_task_move(),
            KeyCode::Char('m') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.start_task_move()
            }
            KeyCode::Char('m') => self.toggle_carryover(storage)?,
            KeyCode::Char('v') => self.open_task_links(),
            // Clearing several tasks takes Shift, so a stray `x` does nothing.
            KeyCode::Char('X') => self.clear_completed(storage)?,
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.clear_completed(storage)?;
            }
            KeyCode::Char('J') => self.move_selected_task(true, count.unwrap_or(1), storage)?,
            KeyCode::Char('K') => self.move_selected_task(false, count.unwrap_or(1), storage)?,
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_selected_task(true, count.unwrap_or(1), storage)?;
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_selected_task(false, count.unwrap_or(1), storage)?;
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_task_selection(true, count),
            KeyCode::Char('k') | KeyCode::Up => self.move_task_selection(false, count),
            KeyCode::Char('H') => self.move_section_tab(false, count.unwrap_or(1), storage)?,
            KeyCode::Char('L') => self.move_section_tab(true, count.unwrap_or(1), storage)?,
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_section_tab(false, count.unwrap_or(1), storage)?;
            }
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_section_tab(true, count.unwrap_or(1), storage)?;
            }
            KeyCode::Char('h') => self.cycle_tab(false, count),
            KeyCode::Char('l') => self.cycle_tab(true, count),
            KeyCode::Char('s') => self.pending_section_jump = Some(Instant::now()),
            KeyCode::Tab | KeyCode::BackTab => self.cycle_tab(key.code == KeyCode::Tab, None),
            KeyCode::PageUp => {
                self.move_selection_by_rows(false, usize::from(self.viewport.height))
            }
            KeyCode::PageDown => {
                self.move_selection_by_rows(true, usize::from(self.viewport.height))
            }
            KeyCode::Char('g' | 'G') | KeyCode::Home | KeyCode::End if !self.tasks.is_empty() => {
                let first = key.code == KeyCode::Home
                    || (key.code == KeyCode::Char('g')
                        && !key.modifiers.contains(KeyModifiers::SHIFT));
                let visible = self.active_view_task_indices();
                let index = if first {
                    visible.first()
                } else {
                    visible.last()
                };

                let from = self.position();
                self.list.select(index.copied());
                self.viewport.reveal_selection = true;
                self.record_jump(from);
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some(index) = self.list.selected() {
                    self.toggle_completion(index, storage)?;
                }
            }
            KeyCode::Char('a' | 'o' | 'O') => {
                let placement = match key.code {
                    KeyCode::Char('a') => AddPlacement::End,
                    KeyCode::Char('O') => AddPlacement::Above,
                    _ if key.modifiers.contains(KeyModifiers::SHIFT) => AddPlacement::Above,
                    _ => AddPlacement::Below,
                };

                self.mode = Mode::Adding(TextInput::default(), placement);

                // A section tab starts new tasks with its own section suggested.
                if let Some(current) = self.scope_label()
                    && matches!(self.view, SectionView::Named(_))
                {
                    let labels = self.section_labels();
                    let current = labels.iter().position(|label| *label == current);

                    self.section_suggestions =
                        current.map(|current| SectionSuggestions { labels, current });
                }
            }
            KeyCode::Char('e') => {
                if let Some(index) = self.list.selected() {
                    self.mode = Mode::Editing {
                        index,
                        input: self.tasks[index].full_text().into(),
                    };
                }
            }
            KeyCode::Char('E') => self.start_rename_section(),
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(index) = self.list.selected() {
                    self.delete_task(index, "delete task", storage)?;
                    self.show_routine_message("Deleted task");
                }
            }
            KeyCode::Char('D')
                if (0..self.tasks.len()).any(|index| {
                    self.task_in_active_view(index)
                        && self.tasks[index].status != TaskStatus::Carried
                }) =>
            {
                self.mode = Mode::ConfirmClearNonCarried
            }
            _ => {}
        }

        Ok(false)
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.status_message = None;
        self.pending_count = None;
        self.pending_section_jump = None;

        // Several lines pasted while browsing or adding may be a list, so ask whether to add
        // them as separate tasks. A section suggestion stays pending for Esc to return to.
        let lines = text
            .split(['\n', '\r', '\u{2028}', '\u{2029}'])
            .filter(|line| line.chars().any(|c| !c.is_whitespace() && !c.is_control()))
            .count();

        if lines > 1 && matches!(self.mode, Mode::Normal | Mode::Adding(..)) {
            let default_section = match self.view {
                SectionView::Named(_) => self.scope_label(),
                SectionView::All | SectionView::Unsectioned => None,
            };
            let tasks = crate::paste::parse_list(text, default_section.as_deref());

            if !tasks.is_empty() {
                let adding = match std::mem::replace(&mut self.mode, Mode::Normal) {
                    Mode::Adding(input, placement) => Some((input, placement)),
                    _ => None,
                };

                self.mode = Mode::ConfirmPaste(PastedList {
                    tasks,
                    text: text.to_owned(),
                    adding,
                });

                return;
            }
        }

        self.paste_into_input(text);
    }

    // The paste as one line of the current text input: line breaks become spaces.
    fn paste_into_input(&mut self, text: &str) {
        self.accept_section_suggestion();
        let previous_query = self.search_query().map(str::to_owned);
        let previous_filter = self.template_filter().map(str::to_owned);

        if let Some(input) = self.mode.text_input_mut() {
            let normalized: String = text
                .replace("\r\n", "\n")
                .chars()
                .map(single_line_character)
                .collect();

            input.insert(&normalized);
        }

        self.refresh_search(previous_query.as_deref());
        self.refresh_section_picker();
        self.refresh_task_move();
        self.refresh_template_filter(previous_filter.as_deref());
        self.refresh_task_finder();
        self.explain_rename_problem();
        self.explain_template_name_problem();
    }

    pub fn handle_mouse(&mut self, event: MouseEvent, rows: Rect, storage: &Storage) -> Result<()> {
        self.status_message = None;
        self.pending_count = None;
        self.pending_section_jump = None;

        // The keyboard reference replaces the checklist: the wheel scrolls it, and clicks do
        // nothing.
        if matches!(self.mode, Mode::Help { .. }) {
            match event.kind {
                MouseEventKind::ScrollDown => self.scroll_help(true, 1),
                MouseEventKind::ScrollUp => self.scroll_help(false, 1),
                _ => {}
            }

            return Ok(());
        }

        // The templates screen and the task finder replace the checklist.
        if matches!(self.mode, Mode::Templates(_)) {
            self.handle_templates_mouse(event);

            return Ok(());
        }

        if matches!(self.mode, Mode::FindingTask(_)) {
            self.handle_task_finder_mouse(event);

            return Ok(());
        }

        if self.mode == Mode::Normal
            && event.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some((_, view)) = self
                .viewport
                .tab_targets
                .iter()
                .find(|(area, _)| area.contains((event.column, event.row).into()))
        {
            let from = self.position();
            self.select_tab(view.clone());
            self.record_jump(from);

            return Ok(());
        }

        if self.mode != Mode::Normal || !rows.contains((event.column, event.row).into()) {
            return Ok(());
        }

        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let row = self.viewport.scroll + usize::from(event.row - rows.y);
                let column = event.column - rows.x;

                // A click on a link opens it instead of checking the task off.
                let link = self
                    .viewport
                    .link_targets_by_row
                    .get(row)
                    .and_then(|targets| {
                        targets
                            .iter()
                            .find(|(columns, _)| columns.contains(&column))
                    })
                    .map(|(_, url)| url.clone());

                if let Some(url) = link {
                    self.open_links(&[url]);
                } else if let Some(index) =
                    self.viewport.task_index_by_row.get(row).copied().flatten()
                {
                    self.toggle_completion(index, storage)?;
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let height = usize::from(rows.height);
                let total_rows = self.viewport.task_index_by_row.len();
                self.viewport.scroll = if event.kind == MouseEventKind::ScrollDown {
                    self.viewport.scroll.saturating_add(1)
                } else {
                    self.viewport.scroll.saturating_sub(1)
                }
                .min(total_rows.saturating_sub(height));
                let end = (self.viewport.scroll + height).min(total_rows);
                let visible_rows = &self.viewport.task_index_by_row[self.viewport.scroll..end];

                if let Some(selected) = self.list.selected()
                    && !visible_rows.contains(&Some(selected))
                {
                    self.list
                        .select(if event.kind == MouseEventKind::ScrollDown {
                            visible_rows.iter().rev().find_map(|&task| task)
                        } else {
                            visible_rows.iter().find_map(|&task| task)
                        });
                }

                self.viewport.reveal_selection = false;
            }
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;

//! Picker: the candidate source panes on this server and on saved machines,
//! attention-first, with type-to-filter.

use crate::herdr::{Snapshot, Source};
use crate::machine::{Machine, SourceKey};
use std::sync::Arc;

/// Candidate sources, refreshed each time the picker is shown. Local rows are there at
/// once; each machine's rows merge in when they arrive.
pub struct Picker {
    sources: Vec<Source>,
    pub filter: String,
    /// The selected row's key, so rows that arrive above it do not move it; `None` or a key
    /// that no longer matches means the first match.
    selected: Option<SourceKey>,
    /// First match shown at the top of the list.
    offset: usize,
    /// Keys of the rows as last drawn, so a click acts on the row the user saw.
    laid_out: Vec<SourceKey>,
    /// The inbox round whose notes this picker accepts.
    pub round: u64,
    /// The machines this picker waits for, in catalog order. Empty: no status line.
    machines: Vec<(Arc<Machine>, Load)>,
}

#[derive(Debug, Clone, PartialEq)]
enum Load {
    Loading,
    Ready,
    Failed(String),
}

impl Picker {
    /// Every Local pane except the focused one and `own_pane`; each of `machines` loading.
    pub fn new(snap: &Snapshot, own_pane: Option<&str>, round: u64, machines: Vec<Arc<Machine>>) -> Self {
        let mut sources: Vec<Source> = snap
            .sources
            .iter()
            .filter(|s| Some(s.pane_id.as_str()) != snap.focused_pane_id.as_deref())
            .filter(|s| Some(s.pane_id.as_str()) != own_pane)
            .cloned()
            .collect();
        sort(&mut sources, &machines);
        Picker {
            sources,
            filter: String::new(),
            selected: None,
            offset: 0,
            laid_out: Vec::new(),
            round,
            machines: machines.into_iter().map(|m| (m, Load::Loading)).collect(),
        }
    }

    /// Sets `machine`'s rows, or why it has none. Replaces rows it had, so a repeat is harmless.
    pub fn merge(&mut self, machine: &Arc<Machine>, result: Result<Vec<Source>, String>) {
        let Some(entry) = self.machines.iter_mut().find(|(m, _)| m.id == machine.id) else { return };
        self.sources.retain(|s| s.owner.machine().is_none_or(|m| m.id != machine.id));
        entry.1 = match result {
            Ok(sources) => {
                self.sources.extend(sources);
                Load::Ready
            }
            Err(why) => Load::Failed(why),
        };
        let order: Vec<Arc<Machine>> = self.machines.iter().map(|(m, _)| Arc::clone(m)).collect();
        sort(&mut self.sources, &order);
    }

    fn matches(&self) -> Vec<&Source> {
        let filter = self.filter.to_lowercase();
        self.sources
            .iter()
            .filter(|s| {
                filter.is_empty()
                    || s.title().to_lowercase().contains(&filter)
                    || s.status.as_deref().is_some_and(|status| status.contains(&filter))
            })
            .collect()
    }

    fn selected_index(&self, matches: &[&Source]) -> usize {
        let key = self.selected.as_ref();
        key.and_then(|key| matches.iter().position(|s| &s.key() == key)).unwrap_or(0)
    }

    pub fn selected(&self) -> Option<&Source> {
        let matches = self.matches();
        matches.get(self.selected_index(&matches)).copied()
    }

    pub fn move_by(&mut self, delta: isize) {
        let matches = self.matches();
        let last = matches.len().saturating_sub(1);
        let index = self.selected_index(&matches).saturating_add_signed(delta).min(last);
        self.selected = matches.get(index).map(|s| s.key());
    }

    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.selected = None;
        self.offset = 0;
    }

    /// The source on list row `row` (0 = first row below the top row), as last laid out.
    pub fn at_row(&self, row: usize) -> Option<&Source> {
        let key = self.laid_out.get(row)?;
        self.sources.iter().find(|s| &s.key() == key)
    }

    /// `rows` lines of at most `cols` cells, the selection shown in reverse video. Scrolls
    /// just enough to keep the selection visible. With machines, the last line is their
    /// status.
    pub fn lines(&mut self, cols: u16, rows: u16) -> Vec<Vec<u8>> {
        let status = (!self.machines.is_empty() && rows > 0).then(|| self.status_line(usize::from(cols)));
        let rows = usize::from(rows) - usize::from(status.is_some());
        let matches = self.matches();
        let mut lines: Vec<Vec<u8>> = if matches.is_empty() {
            let loading: Vec<&str> = self.machines.iter().filter(|(_, load)| *load == Load::Loading).map(|(m, _)| m.label.as_str()).collect();
            let text = match () {
                _ if !loading.is_empty() => format!("loading {}…", loading.join(", ")),
                _ if self.sources.is_empty() => "no other panes".to_string(),
                _ => "no match".to_string(),
            };
            self.laid_out.clear();
            vec![format!("\x1b[2m  {text}").into_bytes()]
        } else {
            let selected = self.selected_index(&matches);
            let pinned = matches[selected].key();
            let offset = if selected < self.offset {
                selected
            } else if rows > 0 && selected >= self.offset + rows {
                selected + 1 - rows
            } else {
                self.offset
            };
            let shown: Vec<&Source> = matches.into_iter().skip(offset).take(rows).collect();
            let lines = shown
                .iter()
                .enumerate()
                .map(|(i, source)| {
                    let text = row_text(source, usize::from(cols));
                    let style = if offset + i == selected { "\x1b[7m" } else { "" };
                    format!("{style}{text}").into_bytes()
                })
                .collect();
            self.laid_out = shown.iter().map(|s| s.key()).collect();
            // Pin the highlighted row, so rows that merge in later cannot move Enter's target.
            self.selected = Some(pinned);
            self.offset = offset;
            lines
        };
        if let Some(status) = status {
            lines.resize(rows, Vec::new());
            lines.push(status.into_bytes());
        }
        lines
    }

    /// `gpu 4 · linuxpc …` while loading, `linuxpc: Permission denied (publickey)` on failure.
    fn status_line(&self, cols: usize) -> String {
        let segments: Vec<String> = self
            .machines
            .iter()
            .map(|(m, load)| match load {
                Load::Loading => format!("{} …", m.label),
                Load::Ready => {
                    let count = self.sources.iter().filter(|s| s.owner.machine().is_some_and(|o| o.id == m.id)).count();
                    format!("{} {count}", m.label)
                }
                Load::Failed(why) => format!("{}: {why}", m.label),
            })
            .collect();
        let text: String = format!("  {}", segments.join(" · ")).chars().take(cols).collect();
        format!("\x1b[2m{text}")
    }
}

/// Attention first, then Local before machines in catalog order, then most recent. Each
/// server counts state changes on its own, so recency orders only rows of one server.
/// Stable: rows that tie keep the snapshot's workspace/tab order.
fn sort(sources: &mut [Source], machines: &[Arc<Machine>]) {
    let rank = |s: &Source| {
        s.owner.machine().map_or(0, |m| 1 + machines.iter().position(|c| c.id == m.id).unwrap_or(machines.len()))
    };
    let attention = |s: &Source| attention(s.status.as_deref());
    sources.sort_by(|a, b| {
        attention(b).cmp(&attention(a)).then(rank(a).cmp(&rank(b))).then(b.state_change_seq.cmp(&a.state_change_seq))
    });
}

/// herdr's attention order: blocked, done (finished, unseen), working, idle, plain shell.
fn attention(status: Option<&str>) -> u8 {
    match status {
        Some("blocked") => 4,
        Some("done") => 3,
        Some("working") => 2,
        Some("idle") => 1,
        _ => 0,
    }
}

/// `! [gpu] ws/tab/label · status`, padded to `cols` so reverse video spans the row.
fn row_text(source: &Source, cols: usize) -> String {
    let marker = match source.status.as_deref() {
        Some("blocked") => '!',
        Some("done") => '*',
        _ => ' ',
    };
    let mut text = format!("{marker} {}", source.title());
    if let Some(status) = &source.status {
        text = format!("{text} · {status}");
    }
    let mut line: String = text.chars().take(cols).collect();
    let pad = cols.saturating_sub(line.chars().count());
    line.extend(std::iter::repeat_n(' ', pad));
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{test_machine, Owner};

    fn source(id: &str, status: Option<&str>, seq: u64) -> Source {
        Source {
            owner: Owner::Local,
            pane_id: id.into(),
            name: format!("ws/tab/{id}"),
            status: status.map(str::to_string),
            state_change_seq: seq,
            cols: 80,
            rows: 24,
        }
    }

    fn snapshot(sources: Vec<Source>, focused: &str) -> Snapshot {
        Snapshot { area: (200, 60), focused_pane_id: Some(focused.into()), sources }
    }

    fn ids(picker: &Picker) -> Vec<&str> {
        picker.matches().iter().map(|s| s.pane_id.as_str()).collect()
    }

    fn text(lines: &[Vec<u8>]) -> Vec<String> {
        lines.iter().map(|line| String::from_utf8_lossy(line).into_owned()).collect()
    }

    #[test]
    fn orders_by_attention_then_recency_and_skips_focused_and_own_pane() {
        let snap = snapshot(
            vec![
                source("shell", None, 0),
                source("idle", Some("idle"), 9),
                source("focused", Some("blocked"), 9),
                source("old-done", Some("done"), 1),
                source("own", None, 0),
                source("working", Some("working"), 5),
                source("blocked", Some("blocked"), 2),
                source("new-done", Some("done"), 7),
            ],
            "focused",
        );
        let picker = Picker::new(&snap, Some("own"), 0, vec![]);
        assert_eq!(ids(&picker), ["blocked", "new-done", "old-done", "working", "idle", "shell"]);
    }

    #[test]
    fn filter_matches_name_or_status_and_resets_selection() {
        let snap = snapshot(vec![source("api", Some("working"), 0), source("logs", None, 0)], "x");
        let mut picker = Picker::new(&snap, None, 0, vec![]);
        picker.move_by(1);
        picker.set_filter("LOG".into());
        assert_eq!(ids(&picker), ["logs"]);
        assert_eq!(picker.selected().unwrap().pane_id, "logs");
        picker.set_filter("work".into());
        assert_eq!(ids(&picker), ["api"]);
    }

    #[test]
    fn selection_clamps_and_list_scrolls_to_keep_it_visible() {
        let snap = snapshot((0..5).map(|i| source(&format!("p{i}"), None, 0)).collect(), "x");
        let mut picker = Picker::new(&snap, None, 0, vec![]);
        picker.move_by(-1);
        assert_eq!(picker.selected().unwrap().pane_id, "p0");
        picker.move_by(10);
        assert_eq!(picker.selected().unwrap().pane_id, "p4");
        let lines = text(&picker.lines(14, 2));
        assert_eq!(lines, ["  ws/tab/p3   ", "\x1b[7m  ws/tab/p4   "]);
        assert_eq!(picker.at_row(0).unwrap().pane_id, "p3");
    }

    #[test]
    fn row_shows_attention_marker_and_status() {
        let line = row_text(&source("claude", Some("blocked"), 0), 40);
        assert_eq!(line.trim_end(), "! ws/tab/claude · blocked");
        assert_eq!(line.chars().count(), 40);
    }

    #[test]
    fn empty_states() {
        let mut picker = Picker::new(&snapshot(vec![source("only", None, 0)], "only"), None, 0, vec![]);
        assert_eq!(text(&picker.lines(40, 5)), ["\x1b[2m  no other panes"]);
        let mut picker = Picker::new(&snapshot(vec![source("a", None, 0)], "x"), None, 0, vec![]);
        picker.set_filter("zzz".into());
        assert_eq!(text(&picker.lines(40, 5)), ["\x1b[2m  no match"]);
        assert!(picker.selected().is_none());
    }

    #[test]
    fn orders_attention_then_local_before_machines_then_recency_within_a_server() {
        let (gpu, linuxpc) = (test_machine("af84", "gpu"), test_machine("a8d8", "linuxpc"));
        let on = |machine: &Arc<Machine>, id: &str, status: Option<&str>, seq: u64| Source {
            owner: Owner::Machine(Arc::clone(machine)),
            ..source(id, status, seq)
        };
        let mut sources = vec![
            on(&linuxpc, "o-idle", Some("idle"), 900),
            source("l-idle", Some("idle"), 1),
            on(&gpu, "d-idle-old", Some("idle"), 2),
            on(&gpu, "d-idle-new", Some("idle"), 50),
            on(&linuxpc, "o-blocked", Some("blocked"), 1),
            source("l-shell", None, 0),
        ];
        sort(&mut sources, &[gpu, linuxpc]);
        let ids: Vec<&str> = sources.iter().map(|s| s.pane_id.as_str()).collect();
        assert_eq!(ids, ["o-blocked", "l-idle", "d-idle-new", "d-idle-old", "o-idle", "l-shell"]);
    }

    fn on(machine: &Arc<Machine>, id: &str, status: Option<&str>, seq: u64) -> Source {
        Source { owner: Owner::Machine(Arc::clone(machine)), ..source(id, status, seq) }
    }

    #[test]
    fn machine_rows_merge_in_and_selection_stays_on_its_key() {
        let gpu = test_machine("af84", "gpu");
        let snap = snapshot(vec![source("l-idle", Some("idle"), 0), source("l-shell", None, 0)], "x");
        let mut picker = Picker::new(&snap, None, 1, vec![Arc::clone(&gpu)]);
        picker.move_by(1);
        assert_eq!(picker.selected().unwrap().pane_id, "l-shell");
        picker.merge(&gpu, Ok(vec![on(&gpu, "d-blocked", Some("blocked"), 3)]));
        assert_eq!(ids(&picker), ["d-blocked", "l-idle", "l-shell"]);
        assert_eq!(picker.selected().unwrap().pane_id, "l-shell");
        picker.merge(&gpu, Ok(vec![on(&gpu, "d-blocked", Some("blocked"), 3)]));
        assert_eq!(ids(&picker), ["d-blocked", "l-idle", "l-shell"]);
    }

    #[test]
    fn default_highlight_stays_on_the_painted_row_when_a_machine_row_sorts_above_it() {
        let gpu = test_machine("af84", "gpu");
        let mut picker = Picker::new(&snapshot(vec![source("l-shell", None, 0)], "x"), None, 1, vec![Arc::clone(&gpu)]);
        picker.lines(40, 5);
        picker.merge(&gpu, Ok(vec![on(&gpu, "d-blocked", Some("blocked"), 3)]));
        assert_eq!(ids(&picker), ["d-blocked", "l-shell"]);
        assert_eq!(picker.selected().unwrap().pane_id, "l-shell");
        let lines = text(&picker.lines(40, 5));
        assert!(lines[1].starts_with("\x1b[7m"), "{lines:?}");
    }

    #[test]
    fn a_machine_pane_with_the_focused_local_id_is_listed() {
        let gpu = test_machine("af84", "gpu");
        let mut picker = Picker::new(&snapshot(vec![source("w1:p1", None, 0)], "w1:p1"), None, 1, vec![Arc::clone(&gpu)]);
        picker.merge(&gpu, Ok(vec![on(&gpu, "w1:p1", None, 0)]));
        assert_eq!(picker.selected().unwrap().key().to_string(), "w1:p1@af84");
    }

    #[test]
    fn filter_matches_machine_label() {
        let gpu = test_machine("af84", "gpu");
        let mut picker = Picker::new(&snapshot(vec![source("api", None, 0)], "x"), None, 1, vec![Arc::clone(&gpu)]);
        picker.merge(&gpu, Ok(vec![on(&gpu, "logs", None, 0)]));
        picker.set_filter("gpu".into());
        assert_eq!(ids(&picker), ["logs"]);
    }

    #[test]
    fn click_resolves_against_rows_as_last_drawn() {
        let gpu = test_machine("af84", "gpu");
        let mut picker = Picker::new(&snapshot(vec![source("api", None, 0)], "x"), None, 1, vec![Arc::clone(&gpu)]);
        picker.lines(40, 5);
        picker.merge(&gpu, Ok(vec![on(&gpu, "hot", Some("blocked"), 1)]));
        assert_eq!(picker.at_row(0).unwrap().pane_id, "api");
        picker.lines(40, 5);
        assert_eq!(picker.at_row(0).unwrap().pane_id, "hot");
    }

    #[test]
    fn status_line_shows_loading_counts_and_failures_on_the_last_row() {
        let (gpu, linuxpc) = (test_machine("af84", "gpu"), test_machine("a8d8", "linuxpc"));
        let machines = vec![Arc::clone(&gpu), Arc::clone(&linuxpc)];
        let mut picker = Picker::new(&snapshot(vec![source("only", None, 0)], "only"), None, 1, machines);
        assert_eq!(text(&picker.lines(40, 3)), ["\x1b[2m  loading gpu, linuxpc…", "", "\x1b[2m  gpu … · linuxpc …"]);
        picker.merge(&gpu, Ok(vec![on(&gpu, "a", None, 0), on(&gpu, "b", None, 0)]));
        picker.merge(&linuxpc, Err("Permission denied (publickey)".into()));
        let lines = text(&picker.lines(60, 3));
        assert_eq!(lines[2], "\x1b[2m  gpu 2 · linuxpc: Permission denied (publickey)");
        assert_eq!(lines.len(), 3);
    }
}

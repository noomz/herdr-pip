mod fleet;
mod herdr;
mod kitty;
mod machine;
mod mirror;
mod picker;
mod raster;
mod scale;
mod state;

use crossterm::event::{self, Event, KeyCode, MouseButton, MouseEventKind};
use crossterm::terminal;
use fleet::{Inbox, Note};
use herdr::Source;
use machine::{Owner, SourceKey};
use kitty::Images;
use mirror::{Ended, Mirror, Observer};
use picker::Picker;
use raster::Raster;
use serde_json::{json, Map, Value};
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PAINT_TICK: Duration = Duration::from_millis(33);
/// The image mirror's frame interval. herdr decodes and re-uploads every picture, so each
/// frame costs the whole session CPU, not just this process.
const IMAGE_TICK: Duration = Duration::from_millis(200);
/// The text mirror's frame interval: herdr redraws the whole float for each repaint.
const TEXT_TICK: Duration = Duration::from_millis(100);
/// How long the kitty graphics probe waits for the terminal's reply.
const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// How often a float peek re-reads its source's size; the source can be resized beside it.
const SOURCE_CHECK: Duration = Duration::from_secs(2);
/// The same for a machine's source, where each read is an ssh exec.
const MACHINE_SOURCE_CHECK: Duration = Duration::from_secs(10);
/// Picker size in percent of the pane surface.
const PICKER_WIDTH: &str = "60%";
const PICKER_HEIGHT: &str = "50%";
const CLOSE_BUTTON: &str = "[x]";

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        Some("launch") => launch(),
        Some("peek") => peek(),
        _ => Err(io::Error::other("usage: herdr-pip launch|peek")),
    };
    if let Err(err) = result {
        eprintln!("herdr-pip: {err}");
        std::process::exit(1);
    }
}

/// Plugin action: open the peek, at the source's ratio size when `PIP_SOURCE` names a pane
/// (`w1:p3`, or `w1:p3@gpu` on a saved machine), else at picker size. A float peek hides
/// while its Local source is focused. Reading a machine's source here blocks this one-shot
/// action, not the peek, which gets the result in its env.
fn launch() -> io::Result<()> {
    let Some(raw) = std::env::var("PIP_SOURCE").ok().filter(|id| !id.is_empty()) else {
        return herdr::open_peek(None, json!(PICKER_WIDTH), json!(PICKER_HEIGHT), Map::new());
    };
    let source = find_source(&raw.parse()?)?;
    let (width, height) = ratio_size(&source, herdr::snapshot()?.area, scale::load());
    let env = Map::from_iter([
        ("PIP_SOURCE".to_string(), Value::from(source.key().to_string())),
        ("PIP_SOURCE_INFO".to_string(), Value::from(source.info().to_string())),
    ]);
    herdr::open_peek(source.hide_rule(), json!(width), json!(height), env)
}

/// The source `key` names, read from its owner.
fn find_source(key: &SourceKey) -> io::Result<Source> {
    owner_of(key)?
        .snapshot()?
        .sources
        .into_iter()
        .find(|s| s.pane_id == key.pane_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("pane {key} not found")))
}

/// Reads herdr's machine catalog only for a machine's key.
fn owner_of(key: &SourceKey) -> io::Result<Owner> {
    let catalog = if key.machine.is_some() { machine::catalog() } else { Vec::new() };
    machine::resolve(key, &catalog)
}

/// The peek's starting source. `launch` passes what it read in `PIP_SOURCE_INFO`, so a
/// machine's source shows at once; without it (a peek run by hand) the owner is read here.
fn start_source(raw: &str) -> io::Result<Source> {
    let key: SourceKey = raw.parse()?;
    let info = std::env::var("PIP_SOURCE_INFO").ok().and_then(|info| serde_json::from_str::<Value>(&info).ok());
    let Some(info) = info else { return find_source(&key) };
    Source::from_info(owner_of(&key)?, key.pane_id, &info).ok_or_else(|| io::Error::other("PIP_SOURCE_INFO: unexpected shape"))
}

/// Outer popup size: the source scaled by `scale` percent plus border and top row,
/// clamped to at least 30x8 and at most 90%x85% of the pane surface.
fn ratio_size(source: &Source, area: (u16, u16), scale: u32) -> (u16, u16) {
    let fit = |cells: u16, chrome: u32, min: u32, max_pct: u32, area: u16| {
        let max = u32::from(area) * max_pct / 100;
        (u32::from(cells) * scale / 100 + chrome).min(max).max(min) as u16
    };
    (fit(source.cols, 2, 30, 90, area.0), fit(source.rows, 3, 8, 85, area.1))
}

/// The peek process: top row with source or filter and `[x]`; below it the picker or a
/// read-only mirror, an image mirror when the terminal has kitty graphics, else a text
/// mirror. `PIP_SOURCE` skips the picker.
fn peek() -> io::Result<()> {
    // A float stays open across a jump and switches between picker and mirror in place.
    let float_id = std::env::var("HERDR_FLOAT_ID").ok();
    let own_pane = std::env::var("HERDR_PANE_ID").ok();
    let mut inbox = Inbox::new();
    let mut notice = None;
    // An unresolvable or unobservable source opens the picker with the reason instead of an
    // empty float.
    let start = std::env::var("PIP_SOURCE").ok().filter(|id| !id.is_empty());
    let mut view = match start.map(|raw| start_source(&raw).and_then(View::mirror)) {
        Some(Ok(view)) => view,
        Some(Err(err)) => {
            notice = Some(err.to_string());
            picker(own_pane.as_deref(), &mut inbox)?
        }
        None => picker(own_pane.as_deref(), &mut inbox)?,
    };
    let mut screen = Screen::enter()?;
    let mut raster = None;
    if kitty::probe(PROBE_TIMEOUT)? {
        let (loaded, font_error) = Raster::load();
        raster = Some(loaded);
        notice = font_error.or(notice);
    }
    let first_check = Instant::now() + if let View::Mirror { source, .. } = &view { source_check(source) } else { SOURCE_CHECK };
    let mut size_check = SizeCheck { next: first_check, in_flight: None };
    let mut scale = scale::load();
    let mut mode = MirrorMode::load();
    loop {
        for note in inbox.drain() {
            match (note, &mut view) {
                (Note::Sources { round, machine, result }, View::Picker(picker)) if round == picker.round => {
                    picker.merge(&machine, result);
                }
                (Note::Sized { key, current }, View::Mirror { source, observer }) => {
                    if let Some(resized) = size_check.landed(Some(source), &key, current, Instant::now()) {
                        match observe(&resized) {
                            Ok(resized_observer) => {
                                *observer = resized_observer;
                                *source = resized;
                                screen.invalidate();
                            }
                            Err(err) => notice = Some(err.to_string()),
                        }
                    }
                }
                (Note::Sized { key, current }, View::Picker(_)) => {
                    size_check.landed(None, &key, current, Instant::now());
                }
                (Note::Jumped { key, result }, View::Mirror { source, .. }) if key == source.key() => match result {
                    Ok(()) if float_id.is_none() && source.owner == Owner::Local => return Ok(()),
                    Ok(()) => notice = jumped_notice(source),
                    Err(why) => notice = Some(labelled(source, why)),
                },
                _ => {}
            }
        }
        match &mut view {
            View::Mirror { source, observer } => {
                let ended = observer.mirror.lock().unwrap().ended.clone();
                if let Some(ended) = ended {
                    notice = Some(ended_notice(source, ended));
                    view = show_picker(float_id.as_deref(), own_pane.as_deref(), &mut inbox)?;
                    screen.invalidate();
                    continue;
                }
                if size_check.due(source, Instant::now()) {
                    inbox.check_size(source);
                    size_check.in_flight = Some(source.key());
                }
                let framed = observer.mirror.lock().unwrap().framed;
                let shown = notice.as_deref().or((!framed).then_some("connecting"));
                screen.paint_top_row(&top_row_text(source, shown))?;
                match (&mut raster, mode) {
                    (Some(raster), MirrorMode::Image) => screen.paint_image(&observer.mirror, raster)?,
                    _ => screen.paint_mirror(&observer.mirror)?,
                }
            }
            View::Picker(picker) => {
                screen.clear_image()?;
                screen.paint_top_row(&picker_top_row_text(&picker.filter, notice.as_deref()))?;
                let (cols, rows) = terminal::size()?;
                let body_rows = rows.saturating_sub(1);
                screen.paint_body(picker.lines(cols, body_rows), body_rows)?;
            }
        }
        if !event::poll(PAINT_TICK)? {
            continue;
        }
        let event = event::read()?;
        if let Event::Resize(..) = event {
            screen.invalidate();
            size_check.next = Instant::now();
        }
        let action = match &mut view {
            View::Mirror { .. } => mirror_action(&event)?,
            View::Picker(picker) => picker_action(picker, &event)?,
        };
        match action {
            Action::None => {}
            Action::Close => return Ok(()),
            Action::Jump => {
                let View::Mirror { source, .. } = &view else { continue };
                notice = source.owner.label().map(|label| format!("focusing on {label}…"));
                inbox.jump(source);
            }
            Action::Scale(change) => {
                let View::Mirror { source, .. } = &view else { continue };
                let changed = scale::apply(scale, change);
                if changed == scale && change != scale::Change::Reset {
                    continue;
                }
                scale = changed;
                notice = scale::save(scale).err().map(|err| format!("scale not saved: {err}"));
                // A popup cannot resize; the new scale applies from the next peek.
                let Some(float_id) = &float_id else {
                    notice = notice.or_else(|| Some(format!("{scale}% · resize needs floats")));
                    continue;
                };
                let (width, height) = ratio_size(source, herdr::snapshot()?.area, scale);
                if let Err(err) = herdr::retarget_float(float_id, source.hide_rule(), json!(width), json!(height)) {
                    notice = Some(err.to_string());
                }
                screen.invalidate();
            }
            Action::ToggleMode => {
                if raster.is_none() {
                    notice = Some("image mirror needs kitty graphics".to_string());
                    continue;
                }
                mode = mode.toggled();
                notice = mode.save().err().map(|err| format!("mode not saved: {err}"));
                screen.clear_image()?;
                screen.invalidate();
            }
            Action::Pick => {
                notice = None;
                view = show_picker(float_id.as_deref(), own_pane.as_deref(), &mut inbox)?;
                screen.invalidate();
            }
            // The picker's copy of the source, not a fresh read: a machine's read would block
            // the loop, and a pane closed since then reports itself as `source closed`.
            Action::Peek(source) => {
                let mirror = match View::mirror(source.clone()) {
                    Ok(mirror) => mirror,
                    Err(err) => {
                        notice = Some(err.to_string());
                        continue;
                    }
                };
                notice = None;
                if let Some(float_id) = &float_id {
                    let (width, height) = ratio_size(&source, herdr::snapshot()?.area, scale);
                    let retargeted = herdr::retarget_float(float_id, source.hide_rule(), json!(width), json!(height));
                    notice = retargeted.err().map(|err| err.to_string());
                }
                size_check.next = Instant::now() + source_check(&source);
                view = mirror;
                screen.invalidate();
            }
        }
    }
}

/// What the peek shows below its top row.
enum View {
    Picker(Picker),
    Mirror { source: Source, observer: Observer },
}

impl View {
    fn mirror(source: Source) -> io::Result<Self> {
        let observer = observe(&source)?;
        Ok(View::Mirror { source, observer })
    }
}

/// Errors name the source's machine.
fn observe(source: &Source) -> io::Result<Observer> {
    source
        .owner
        .observe_command(&source.pane_id, source.cols, source.rows)
        .and_then(|command| Observer::spawn(command, source.cols, source.rows))
        .map_err(|err| io::Error::new(err.kind(), labelled(source, err.to_string())))
}

/// Re-reads of the shown source's size: at most one in flight per shown source, so a slow
/// read for a machine's source neither blocks nor is mistaken for a check of the next one.
struct SizeCheck {
    next: Instant,
    /// The source whose check has not reported yet.
    in_flight: Option<SourceKey>,
}

impl SizeCheck {
    fn due(&self, shown: &Source, now: Instant) -> bool {
        now >= self.next && self.in_flight != Some(shown.key())
    }

    /// Settles the check for `key`. Only a check of the `shown` source schedules the next
    /// one, and returns the source at its new size when that changed.
    fn landed(&mut self, shown: Option<&Source>, key: &SourceKey, current: Option<Source>, now: Instant) -> Option<Source> {
        if self.in_flight.as_ref() == Some(key) {
            self.in_flight = None;
        }
        let shown = shown.filter(|s| &s.key() == key)?;
        self.next = now + source_check(shown);
        current.filter(|c| (c.cols, c.rows) != (shown.cols, shown.rows))
    }
}

fn source_check(source: &Source) -> Duration {
    if source.owner == Owner::Local { SOURCE_CHECK } else { MACHINE_SOURCE_CHECK }
}

/// `gpu: why` for a machine's source, `why` for a Local one.
fn labelled(source: &Source, why: String) -> String {
    match source.owner.label() {
        Some(label) => format!("{label}: {why}"),
        None => why,
    }
}

/// herdr cannot switch which machine the client shows, so a jump on a machine moves that
/// machine's focus and the peek says where to look.
fn jumped_notice(source: &Source) -> Option<String> {
    source.owner.label().map(|label| format!("focused on {label} · select {label} to see it"))
}

/// Why the mirror went back to the picker.
fn ended_notice(source: &Source, ended: Ended) -> String {
    match (ended, source.owner.label()) {
        (Ended::Closed, _) => "source closed".to_string(),
        (Ended::Lost(why), Some(label)) => format!("{label}: connection lost: {why}"),
        (Ended::Lost(why), None) => format!("mirror stopped: {why}"),
    }
}

/// A fresh picker; a float also drops its hide rule and returns to picker size.
fn show_picker(float_id: Option<&str>, own_pane: Option<&str>, inbox: &mut Inbox) -> io::Result<View> {
    if let Some(float_id) = float_id {
        herdr::retarget_float(float_id, None, json!(PICKER_WIDTH), json!(PICKER_HEIGHT))?;
    }
    picker(own_pane, inbox)
}

/// Local rows now; each saved machine's rows arrive through `inbox`.
fn picker(own_pane: Option<&str>, inbox: &mut Inbox) -> io::Result<View> {
    let machines = machine::catalog();
    let round = inbox.gather(&machines);
    Ok(View::Picker(Picker::new(&herdr::snapshot()?, own_pane, round, machines)))
}

enum Action {
    None,
    Close,
    Jump,
    /// Back to the picker.
    Pick,
    /// Show this pane in the mirror.
    Peek(Source),
    /// Resize the mirror and remember the new scale.
    Scale(scale::Change),
    /// Switch between the image and text mirror and remember the choice.
    ToggleMode,
}

/// How the mirror is drawn. Image needs kitty graphics; without them the text mirror shows
/// whatever the remembered mode says.
#[derive(Clone, Copy, PartialEq)]
enum MirrorMode {
    Image,
    Text,
}

impl MirrorMode {
    fn load() -> Self {
        match state::read("mode").as_deref().map(str::trim) {
            Some("text") => MirrorMode::Text,
            _ => MirrorMode::Image,
        }
    }

    fn save(self) -> io::Result<()> {
        state::write("mode", if self == MirrorMode::Text { "text" } else { "image" })
    }

    fn toggled(self) -> Self {
        if self == MirrorMode::Text { MirrorMode::Image } else { MirrorMode::Text }
    }
}

fn is_close_click(column: u16, row: u16) -> io::Result<bool> {
    let (cols, _) = terminal::size()?;
    Ok(row == 0 && column >= cols.saturating_sub(CLOSE_BUTTON.len() as u16))
}

/// Mirror keys: Esc/`q` close, Enter or a click on the mirror jumps, `p`/Tab picks,
/// `+`/`-` step the scale and `=` resets it, `m` switches image and text.
fn mirror_action(event: &Event) -> io::Result<Action> {
    Ok(match event {
        Event::Key(key) => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Action::Close,
            KeyCode::Enter => Action::Jump,
            KeyCode::Char('p') | KeyCode::Tab => Action::Pick,
            KeyCode::Char('+') => Action::Scale(scale::Change::Larger),
            KeyCode::Char('-') => Action::Scale(scale::Change::Smaller),
            KeyCode::Char('=') => Action::Scale(scale::Change::Reset),
            KeyCode::Char('m') => Action::ToggleMode,
            _ => Action::None,
        },
        Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
            if is_close_click(mouse.column, mouse.row)? {
                Action::Close
            } else if mouse.row > 0 {
                Action::Jump
            } else {
                Action::None
            }
        }
        _ => Action::None,
    })
}

/// Picker keys: typing filters; with an empty filter `j`/`k` move and `q` closes.
/// Esc clears the filter, then closes. Enter or a click on a row peeks; the wheel moves.
fn picker_action(picker: &mut Picker, event: &Event) -> io::Result<Action> {
    let peek = |source: Option<&Source>| source.map_or(Action::None, |s| Action::Peek(s.clone()));
    Ok(match event {
        Event::Key(key) => match key.code {
            KeyCode::Esc if !picker.filter.is_empty() => {
                picker.set_filter(String::new());
                Action::None
            }
            KeyCode::Esc => Action::Close,
            KeyCode::Char('q') if picker.filter.is_empty() => Action::Close,
            KeyCode::Char('j') if picker.filter.is_empty() => {
                picker.move_by(1);
                Action::None
            }
            KeyCode::Char('k') if picker.filter.is_empty() => {
                picker.move_by(-1);
                Action::None
            }
            KeyCode::Down => {
                picker.move_by(1);
                Action::None
            }
            KeyCode::Up => {
                picker.move_by(-1);
                Action::None
            }
            KeyCode::Char(c) => {
                picker.set_filter(format!("{}{c}", picker.filter));
                Action::None
            }
            KeyCode::Backspace => {
                let mut filter = picker.filter.clone();
                filter.pop();
                picker.set_filter(filter);
                Action::None
            }
            KeyCode::Enter => peek(picker.selected()),
            _ => Action::None,
        },
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if is_close_click(mouse.column, mouse.row)? => Action::Close,
            MouseEventKind::Down(MouseButton::Left) if mouse.row > 0 => {
                peek(picker.at_row(usize::from(mouse.row - 1)))
            }
            MouseEventKind::ScrollDown => {
                picker.move_by(1);
                Action::None
            }
            MouseEventKind::ScrollUp => {
                picker.move_by(-1);
                Action::None
            }
            _ => Action::None,
        },
        _ => Action::None,
    })
}

fn top_row_text(source: &Source, notice: Option<&str>) -> String {
    let mut text = source.title();
    if let Some(status) = source.status.as_deref() {
        text = format!("{text} · {status}");
    }
    with_notice(text, notice)
}

fn picker_top_row_text(filter: &str, notice: Option<&str>) -> String {
    let text = if filter.is_empty() { "pick a pane, type to filter".to_string() } else { format!("filter: {filter}") };
    with_notice(text, notice)
}

fn with_notice(text: String, notice: Option<&str>) -> String {
    match notice {
        Some(notice) => format!("{text} · {notice}"),
        None => text,
    }
}

/// Raw-mode alternate screen with SGR mouse reporting, restored on drop.
struct Screen {
    out: io::Stdout,
    drawn_top_row: Option<String>,
    /// Body rows as last drawn from screen row 2 down; `None` forces a full repaint.
    drawn_body: Option<Vec<Vec<u8>>>,
    images: Images,
    painted: Instant,
}

impl Screen {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[2J")?;
        out.flush()?;
        Ok(Screen { out, drawn_top_row: None, drawn_body: None, images: Images::default(), painted: Instant::now() })
    }

    /// Re-sends the mirror as one picture letterboxed below the top row: right after an
    /// invalidate, else at most every `IMAGE_TICK` and only when a frame arrived.
    fn paint_image(&mut self, mirror: &Mutex<Mirror>, raster: &mut Raster) -> io::Result<()> {
        let (cols, rows) = terminal::size()?;
        let body_rows = rows.saturating_sub(1);
        let mut mirror = mirror.lock().unwrap();
        let due = mirror.dirty && self.painted.elapsed() >= IMAGE_TICK;
        if (self.drawn_body.is_some() && !due) || cols == 0 || body_rows == 0 {
            return Ok(());
        }
        mirror.dirty = false;
        let (source_screen, size) = mirror.screen();
        let (dx, dy, c, r) = kitty::letterbox(size, (cols, body_rows));
        // About one font cell per shown cell: finer detail would be scaled away by the
        // terminal after herdr has already paid to decode and forward it.
        let ratio = (f32::from(size.0) / f32::from(c.max(1))).min(f32::from(size.1) / f32::from(r.max(1)));
        let shrink = (ratio.round() as usize).max(1);
        let picture = raster.render(source_screen, size.0, size.1).shrink(shrink);
        drop(mirror);
        // Blank the text cells under and beside the picture.
        self.paint_body(Vec::new(), body_rows)?;
        self.images.place(&mut self.out, &picture, (1 + dx, 2 + dy), (c, r))?;
        self.painted = Instant::now();
        Ok(())
    }

    fn clear_image(&mut self) -> io::Result<()> {
        self.images.clear(&mut self.out)
    }

    fn invalidate(&mut self) {
        self.drawn_top_row = None;
        self.drawn_body = None;
    }

    /// Repaints the mirror right after an invalidate, else at most every `TEXT_TICK` and
    /// only when a frame arrived.
    fn paint_mirror(&mut self, mirror: &Mutex<Mirror>) -> io::Result<()> {
        let mut mirror = mirror.lock().unwrap();
        let due = mirror.dirty && self.painted.elapsed() >= TEXT_TICK;
        if self.drawn_body.is_some() && !due {
            return Ok(());
        }
        self.painted = Instant::now();
        mirror.dirty = false;
        let (cols, rows) = terminal::size()?;
        let body_rows = rows.saturating_sub(1);
        let lines = mirror.visible_rows(cols, body_rows);
        drop(mirror);
        self.paint_body(lines, body_rows)
    }

    /// Repaints the body rows that changed since the last paint, in one synchronized update.
    fn paint_body(&mut self, mut lines: Vec<Vec<u8>>, rows: u16) -> io::Result<()> {
        lines.resize(usize::from(rows), Vec::new());
        let drawn = self.drawn_body.take().unwrap_or_default();
        let mut changed = lines.iter().enumerate().filter(|(i, line)| drawn.get(*i) != Some(line)).peekable();
        if changed.peek().is_some() {
            let mut buf = b"\x1b[?2026h".to_vec();
            for (i, line) in changed {
                write!(buf, "\x1b[{};1H\x1b[0m\x1b[2K", i + 2)?;
                buf.extend_from_slice(line);
                buf.extend_from_slice(b"\x1b[0m");
            }
            buf.extend_from_slice(b"\x1b[?2026l");
            self.out.write_all(&buf)?;
            self.out.flush()?;
        }
        self.drawn_body = Some(lines);
        Ok(())
    }

    /// Dim source text on the left, `[x]` on the right; redrawn only when it changes.
    fn paint_top_row(&mut self, text: &str) -> io::Result<()> {
        let (cols, _) = terminal::size()?;
        let line = top_row_line(text, cols as usize);
        if self.drawn_top_row.as_deref() == Some(line.as_str()) {
            return Ok(());
        }
        write!(self.out, "\x1b[1;1H\x1b[2m{line}\x1b[0m")?;
        self.out.flush()?;
        self.drawn_top_row = Some(line);
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.clear_image();
        let _ = self.out.write_all(b"\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l");
        let _ = self.out.flush();
        let _ = terminal::disable_raw_mode();
    }
}

/// `text` truncated and padded so the close button lands in the last columns.
fn top_row_line(text: &str, cols: usize) -> String {
    let room = cols.saturating_sub(CLOSE_BUTTON.len() + 1);
    let mut left: String = format!(" {text}").chars().take(room).collect();
    let pad = room.saturating_sub(left.chars().count());
    left.extend(std::iter::repeat_n(' ', pad + 1));
    if cols >= CLOSE_BUTTON.len() {
        left.push_str(CLOSE_BUTTON);
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(cols: u16, rows: u16) -> Source {
        Source { owner: machine::Owner::Local, pane_id: "w1:p1".into(), name: "ws/tab/pane".into(), status: None, state_change_seq: 0, cols, rows }
    }

    #[test]
    fn a_size_note_applies_only_to_the_shown_source() {
        let now = Instant::now();
        let remote = Source { owner: Owner::Machine(machine::test_machine("af84", "gpu")), ..source(80, 24) };
        let local = source(80, 24);
        let mut check = SizeCheck { next: now, in_flight: Some(remote.key()) };
        assert!(check.due(&local, now), "a hung check of the previous source holds up the shown one");
        check.in_flight = Some(local.key());
        assert!(!check.due(&local, now), "two checks of one source in flight");
        let later = now + Duration::from_secs(1);
        assert_eq!(check.landed(Some(&local), &remote.key(), Some(source(100, 30)), later), None);
        assert_eq!(check.in_flight, Some(local.key()), "the previous source's note settled the shown one's check");
        assert_eq!(check.next, now);
        assert_eq!(check.landed(Some(&local), &local.key(), Some(source(100, 30)), later), Some(source(100, 30)));
        assert_eq!((check.in_flight.clone(), check.next), (None, later + SOURCE_CHECK));
        assert_eq!(check.landed(Some(&local), &local.key(), Some(source(80, 24)), later), None);
    }

    #[test]
    fn ratio_size_scales_source_and_adds_chrome() {
        assert_eq!(ratio_size(&source(124, 63), (252, 65), 50), (64, 34));
    }

    #[test]
    fn ratio_size_clamps_to_minimum_and_area() {
        assert_eq!(ratio_size(&source(20, 6), (252, 65), 50), (30, 8));
        assert_eq!(ratio_size(&source(250, 63), (252, 65), 100), (226, 55));
    }

    #[test]
    fn top_row_puts_close_button_in_last_columns() {
        let line = top_row_line("Personal/dev/claude · working", 20);
        assert_eq!(line.chars().count(), 20);
        assert!(line.ends_with(" [x]"));
        assert!(line.starts_with(" Personal/dev/cl"));
    }
}

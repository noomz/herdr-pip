//! Text mirror: a `terminal session observe` child, local or over ssh, feeding a local
//! `vt100` grid.

use base64::Engine;
use serde_json::Value;
use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

/// Why the stream stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// herdr sent `terminal.closed`: the pane is gone or the observer was refused.
    Closed,
    /// The stream ended without a close record: the child or its connection died. Carries
    /// the child's first stderr line, such as ssh's reason.
    Lost(String),
}

/// The source's screen as last observed, shared between the reader thread and the painter.
pub struct Mirror {
    parser: vt100::Parser,
    /// Set by every applied frame, cleared by the painter.
    pub dirty: bool,
    /// Set once, when the stream stops.
    pub ended: Option<Ended>,
    /// Whether any frame arrived yet; a cold ssh can take seconds.
    pub framed: bool,
}

impl Mirror {
    fn new(cols: u16, rows: u16) -> Self {
        // One spare column: with a request narrower than the grid, vt100 never joins
        // wrapped rows, so each row's bytes move the cursor only within that row.
        Mirror { parser: vt100::Parser::new(rows, cols + 1, 0), dirty: false, ended: None, framed: false }
    }

    /// Applies one NDJSON record from the observe stream.
    fn apply(&mut self, line: &str) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match record["type"].as_str() {
            Some("terminal.frame") => {
                let bytes = record["bytes"].as_str().unwrap_or("");
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(bytes) {
                    self.parser.process(&bytes);
                    self.dirty = true;
                    self.framed = true;
                }
            }
            Some("terminal.closed") => self.ended = Some(Ended::Closed),
            _ => {}
        }
    }

    /// The source's screen and its size (columns, rows), without the spare column.
    pub fn screen(&self) -> (&vt100::Screen, (u16, u16)) {
        let screen = self.parser.screen();
        let (rows, grid_cols) = screen.size();
        (screen, (grid_cols - 1, rows))
    }

    /// The left `cols` columns of the last `rows` rows that end at the source's content
    /// (its last non-blank row or the cursor row, whichever is lower), so a short output
    /// still shows instead of the blank rows below it. Each row is self-contained
    /// formatted bytes that start from default attributes at the row's first column.
    pub fn visible_rows(&self, cols: u16, rows: u16) -> Vec<Vec<u8>> {
        let screen = self.parser.screen();
        let grid_cols = screen.size().1;
        let width = cols.min(grid_cols - 1);
        let last_text = screen
            .rows(0, grid_cols)
            .enumerate()
            .filter(|(_, row)| !row.trim().is_empty())
            .last()
            .map_or(0, |(i, _)| i);
        let end = last_text.max(usize::from(screen.cursor_position().0)) + 1;
        screen.rows_formatted(0, width).take(end).skip(end.saturating_sub(usize::from(rows))).collect()
    }
}

/// A running observe child; killed on drop.
pub struct Observer {
    child: Child,
    pub mirror: Arc<Mutex<Mirror>>,
}

impl Observer {
    /// Runs `command`, an observer of a pane at `cols` x `rows`, its full viewport size so
    /// the mirror can pick the bottom rows.
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> io::Result<Self> {
        // stdin stays piped in `child` until drop: a remote observer exits when it closes.
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        // Drained as it arrives so a chatty child cannot fill the pipe and stall stdout.
        let reason = std::thread::spawn(move || {
            let mut first = None;
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let line = line.trim();
                if first.is_none() && !line.is_empty() {
                    first = Some(line.to_string());
                }
            }
            first
        });
        let mirror = Arc::new(Mutex::new(Mirror::new(cols, rows)));
        let shared = Arc::clone(&mirror);
        // Parses every frame as it arrives, which keeps the grid correct and drains stdout
        // before herdr's 30 s stall timeout drops the observer.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let mut mirror = shared.lock().unwrap();
                mirror.apply(&line);
                if mirror.ended.is_some() {
                    return;
                }
            }
            let why = reason.join().ok().flatten().unwrap_or_else(|| "stream ended".to_string());
            shared.lock().unwrap().ended.get_or_insert(Ended::Lost(why));
        });
        Ok(Observer { child, mirror })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(ansi: &str) -> String {
        let bytes = base64::engine::general_purpose::STANDARD.encode(ansi);
        json!({"type": "terminal.frame", "seq": 1, "encoding": "ansi", "width": 6,
               "height": 4, "full": true, "bytes": bytes})
        .to_string()
    }

    fn text(rows: &[Vec<u8>]) -> Vec<String> {
        rows.iter().map(|row| String::from_utf8_lossy(row).into_owned()).collect()
    }

    #[test]
    fn shows_bottom_rows_and_left_columns() {
        let mut mirror = Mirror::new(6, 4);
        assert!(!mirror.framed);
        mirror.apply(&frame("\x1b[2J\x1b[1;1Haaaaaa\x1b[2;1Hbbbbbb\x1b[3;1Hcccccc\x1b[4;1Hdddddd"));
        assert!(mirror.dirty);
        assert!(mirror.framed);
        assert_eq!(text(&mirror.visible_rows(3, 2)), ["ccc", "ddd"]);
    }

    #[test]
    fn full_width_rows_carry_no_cross_row_cursor_moves() {
        let mut mirror = Mirror::new(6, 2);
        mirror.apply(&frame("\x1b[1;1Habcdef\x1b[2;1Hghij"));
        let rows = mirror.visible_rows(80, 2);
        assert_eq!(text(&rows), ["abcdef", "ghij"]);
        assert!(rows.iter().all(|row| !row.contains(&b'\r') && !row.contains(&b'\n')));
    }

    #[test]
    fn source_shorter_than_mirror_shows_every_row() {
        let mut mirror = Mirror::new(6, 2);
        mirror.apply(&frame("\x1b[1;1Hx\x1b[2;1Hy"));
        assert_eq!(text(&mirror.visible_rows(6, 10)), ["x", "y"]);
    }

    #[test]
    fn anchors_to_content_end_not_blank_rows_below_it() {
        let mut mirror = Mirror::new(6, 6);
        mirror.apply(&frame("\x1b[1;1Ha\x1b[2;1Hb\x1b[3;1H$ "));
        assert_eq!(text(&mirror.visible_rows(6, 2)), ["b", "$ "]);
    }

    #[test]
    fn anchor_includes_cursor_row_below_text() {
        let mut mirror = Mirror::new(6, 6);
        mirror.apply(&frame("\x1b[1;1Ha\x1b[2;1Hb\x1b[4;1H"));
        assert_eq!(text(&mirror.visible_rows(6, 2)), ["", ""]);
        assert_eq!(text(&mirror.visible_rows(6, 3)), ["b", "", ""]);
    }

    #[test]
    fn closed_record_ends_the_mirror() {
        let mut mirror = Mirror::new(6, 2);
        mirror.apply(r#"{"type":"terminal.closed","reason":"detached"}"#);
        assert_eq!(mirror.ended, Some(Ended::Closed));
    }

    fn ended(script: &str) -> Ended {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let observer = Observer::spawn(command, 6, 2).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Some(ended) = observer.mirror.lock().unwrap().ended.clone() {
                return ended;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("stream did not end");
    }

    #[test]
    fn eof_without_close_record_is_lost_with_the_first_stderr_line() {
        assert_eq!(ended("echo >&2; echo 'ssh: connect to host x: refused' >&2; echo more >&2"),
                   Ended::Lost("ssh: connect to host x: refused".into()));
        assert_eq!(ended("exit 0"), Ended::Lost("stream ended".into()));
        assert_eq!(ended(r#"echo '{"type":"terminal.closed"}'; echo late >&2"#), Ended::Closed);
    }

    #[test]
    fn stdin_stays_open_while_the_observer_lives() {
        let mut command = Command::new("sh");
        command.args(["-c", "cat; echo stdin-closed >&2"]);
        let observer = Observer::spawn(command, 6, 2).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(observer.mirror.lock().unwrap().ended, None);
    }
}

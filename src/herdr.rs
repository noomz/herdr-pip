//! Raw JSON client for the herdr socket: one newline-delimited request per connection.

use crate::machine::{Owner, SourceKey};
use serde_json::{json, Map, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

pub fn call(method: &str, params: Value) -> io::Result<Value> {
    let path = std::env::var("HERDR_SOCKET_PATH")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "HERDR_SOCKET_PATH not set"))?;
    let mut stream = UnixStream::connect(path)?;
    let request = json!({"id": "pip", "method": method, "params": params});
    stream.write_all(format!("{request}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let mut response: Value = serde_json::from_str(&line)?;
    if let Some(error) = response.get("error") {
        let code = error["code"].as_str().unwrap_or("error");
        let message = error["message"].as_str().unwrap_or("");
        return Err(io::Error::other(format!("{method}: {code}: {message}")));
    }
    Ok(response["result"].take())
}

/// A pane the peek can show, with its viewport size in cells.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// The server the pane lives on; `pane_id` means nothing without it.
    pub owner: Owner,
    pub pane_id: String,
    pub name: String,
    pub status: Option<String>,
    /// herdr's agent state-change counter; higher is more recent, 0 for plain shells.
    pub state_change_seq: u64,
    pub cols: u16,
    pub rows: u16,
}

impl Source {
    pub fn key(&self) -> SourceKey {
        SourceKey { machine: self.owner.machine().map(|m| m.id.clone()), pane_id: self.pane_id.clone() }
    }

    /// The pane a float hides while focused. herdr checks it against the Local focus, and a
    /// machine's pane id can name an unrelated Local pane.
    pub fn hide_rule(&self) -> Option<&str> {
        matches!(self.owner, Owner::Local).then_some(self.pane_id.as_str())
    }

    /// What a peek needs to show this source without reading its owner again.
    pub fn info(&self) -> Value {
        json!({"name": self.name, "status": self.status, "state_change_seq": self.state_change_seq,
               "cols": self.cols, "rows": self.rows})
    }

    pub fn from_info(owner: Owner, pane_id: String, info: &Value) -> Option<Source> {
        let size = |key: &str| info[key].as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0);
        Some(Source {
            owner,
            pane_id,
            name: info["name"].as_str()?.to_string(),
            status: info["status"].as_str().map(str::to_string),
            state_change_seq: info["state_change_seq"].as_u64().unwrap_or(0),
            cols: size("cols")?,
            rows: size("rows")?,
        })
    }

    /// `[gpu] ws/tab/pane` for a machine's pane, `ws/tab/pane` for a Local one.
    pub fn title(&self) -> String {
        match self.owner.label() {
            Some(label) => format!("[{label}] {}", self.name),
            None => self.name.clone(),
        }
    }
}

/// The parts of `session.snapshot` the plugin reads.
pub struct Snapshot {
    /// Pane surface of the focused tab, the area popup sizes resolve against.
    pub area: (u16, u16),
    pub focused_pane_id: Option<String>,
    pub sources: Vec<Source>,
}

pub fn snapshot() -> io::Result<Snapshot> {
    parse_snapshot(&call("session.snapshot", json!({}))?["snapshot"], &Owner::Local)
        .ok_or_else(|| io::Error::other("session.snapshot: unexpected shape"))
}

/// Points a float peek at a new source (or none, for the picker) and resizes it.
pub fn retarget_float(float_id: &str, hide_while_focused: Option<&str>, width: Value, height: Value) -> io::Result<()> {
    call("float.set_hide_rule", json!({"float_id": float_id, "pane_id": hide_while_focused}))?;
    call("float.resize", json!({"float_id": float_id, "width": width, "height": height})).map(drop)
}

/// How the peek pane opens.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Placement<'a> {
    /// Session-modal popup, available on every herdr.
    Popup,
    /// Non-modal float (fork herdr), hidden while `hide_while_focused` is the focused pane.
    /// `focus` gives it keyboard focus on open.
    Float { hide_while_focused: Option<&'a str>, focus: bool },
}

/// The float for a peek on `source`, or on the picker when there is none. The picker takes
/// focus so typing filters it; a mirror leaves focus on the pane you are typing in.
fn float_placement(source: Option<&str>) -> Placement<'_> {
    Placement::Float { hide_while_focused: source, focus: source.is_none() }
}

/// Opens the peek on `source` (or the picker) as a float, or as a popup when the server
/// rejects the float. `width`/`height` are outer cells (a number) or a percent of the pane
/// surface ("60%").
pub fn open_peek(
    source: Option<&str>,
    width: Value,
    height: Value,
    env: Map<String, Value>,
) -> io::Result<()> {
    let plugin_id = std::env::var("HERDR_PLUGIN_ID")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "HERDR_PLUGIN_ID not set"))?;
    let open = |placement| {
        let params = open_params(&plugin_id, placement, width.clone(), height.clone(), env.clone());
        call("plugin.pane.open", params).map(drop)
    };
    // Fork builds before float focus reject `focus` on a float; the modal popup still
    // takes typing, which an unfocused picker float would not.
    open(float_placement(source)).or_else(|_| open(Placement::Popup))
}

fn open_params(
    plugin_id: &str,
    placement: Placement,
    width: Value,
    height: Value,
    env: Map<String, Value>,
) -> Value {
    let mut params = json!({
        "plugin_id": plugin_id,
        "entrypoint": "peek",
        "placement": "popup",
        "width": width,
        "height": height,
        "env": env,
    });
    if let Placement::Float { hide_while_focused, focus } = placement {
        params["placement"] = json!("float");
        if let Some(pane_id) = hide_while_focused {
            params["hide_while_focused"] = json!(pane_id);
        }
        if focus {
            params["focus"] = json!(true);
        }
    }
    params
}

pub fn parse_snapshot(snap: &Value, owner: &Owner) -> Option<Snapshot> {
    let focused_tab_id = snap["focused_tab_id"].as_str()?;
    let layouts = snap["layouts"].as_array()?;
    let label = |list: &str, key: &str, id: &str| {
        snap[list]
            .as_array()
            .and_then(|items| items.iter().find(|item| item[key] == id))
            .and_then(|item| item["label"].as_str())
            .unwrap_or(id)
            .to_string()
    };

    let area = layouts
        .iter()
        .find(|layout| layout["tab_id"] == focused_tab_id)
        .map(|layout| rect_size(&layout["area"]))?;

    let sources = snap["panes"]
        .as_array()?
        .iter()
        .filter_map(|pane| {
            let pane_id = pane["pane_id"].as_str().filter(|id| crate::machine::check_pane_id(id).is_ok())?;
            let rect = layouts.iter().find_map(|layout| {
                layout["panes"]
                    .as_array()?
                    .iter()
                    .find(|p| p["pane_id"] == pane_id)
                    .map(|p| &p["rect"])
            })?;
            let (width, height) = rect_size(rect);
            let rows = pane["scroll"]["viewport_rows"].as_u64().map_or(height, |r| r as u16);
            // Borders take the same cells on each axis; overshooting by a gutter column only
            // adds blank cells to the observed frame.
            let cols = width.saturating_sub(height.saturating_sub(rows));
            let pane_label = pane["label"]
                .as_str()
                .or(pane["agent"].as_str())
                .or(pane["terminal_title_stripped"].as_str().filter(|t| !t.is_empty()))
                .unwrap_or(pane_id);
            let state_change_seq = snap["agents"]
                .as_array()
                .and_then(|agents| agents.iter().find(|agent| agent["pane_id"] == pane_id))
                .and_then(|agent| agent["state_change_seq"].as_u64())
                .unwrap_or(0);
            let status = pane["agent_status"]
                .as_str()
                .filter(|s| pane["agent"].is_string() && *s != "unknown")
                .map(str::to_string);
            Some(Source {
                owner: owner.clone(),
                pane_id: pane_id.to_string(),
                name: format!(
                    "{}/{}/{}",
                    label("workspaces", "workspace_id", pane["workspace_id"].as_str()?),
                    label("tabs", "tab_id", pane["tab_id"].as_str()?),
                    pane_label
                ),
                status,
                state_change_seq,
                cols: cols.max(1),
                rows: rows.max(1),
            })
        })
        .collect();

    let focused_pane_id = snap["focused_pane_id"].as_str().map(str::to_string);
    Some(Snapshot { area, focused_pane_id, sources })
}

fn rect_size(rect: &Value) -> (u16, u16) {
    let get = |key: &str| rect[key].as_u64().unwrap_or(0) as u16;
    (get("width"), get("height"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_float_hides_while_source_focused_and_leaves_focus() {
        let env = Map::from_iter([("PIP_SOURCE".to_string(), json!("w1:p1"))]);
        let params = open_params("herdr-pip", float_placement(Some("w1:p1")), json!(64), json!(34), env);
        assert_eq!(params["placement"], "float");
        assert_eq!(params["hide_while_focused"], "w1:p1");
        assert_eq!(params["env"]["PIP_SOURCE"], "w1:p1");
        assert!(params.get("focus").is_none());
    }

    #[test]
    fn picker_float_takes_focus() {
        let params = open_params("herdr-pip", float_placement(None), json!("60%"), json!("50%"), Map::new());
        assert_eq!(params["placement"], "float");
        assert!(params.get("hide_while_focused").is_none());
        assert_eq!(params["focus"], true);
    }

    #[test]
    fn popup_params_carry_no_float_fields() {
        let params = open_params("herdr-pip", Placement::Popup, json!(64), json!(34), Map::new());
        assert_eq!(params["placement"], "popup");
        assert!(params.get("hide_while_focused").is_none());
    }

    #[test]
    fn parses_sources_with_names_sizes_and_agent_status() {
        let snap = json!({
            "focused_pane_id": "w1:p2",
            "focused_tab_id": "w1:t1",
            "workspaces": [{"workspace_id": "w1", "label": "Personal"}],
            "tabs": [{"tab_id": "w1:t1", "label": "dev"}],
            "layouts": [{
                "tab_id": "w1:t1",
                "area": {"x": 0, "y": 0, "width": 252, "height": 65},
                "panes": [
                    {"pane_id": "w1:p1", "rect": {"x": 0, "y": 0, "width": 126, "height": 65}},
                    {"pane_id": "w1:p2", "rect": {"x": 126, "y": 0, "width": 126, "height": 65}}
                ]
            }],
            "agents": [{"pane_id": "w1:p1", "state_change_seq": 12}],
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1", "label": null,
                 "agent": "claude", "agent_status": "working", "scroll": {"viewport_rows": 63}},
                {"pane_id": "w1:p2", "workspace_id": "w1", "tab_id": "w1:t1", "label": "logs",
                 "agent": null, "agent_status": "unknown", "scroll": {"viewport_rows": 63}}
            ]
        });
        let parsed = parse_snapshot(&snap, &Owner::Local).unwrap();
        assert_eq!(parsed.area, (252, 65));
        assert_eq!(parsed.focused_pane_id.as_deref(), Some("w1:p2"));
        assert_eq!(
            parsed.sources,
            vec![
                Source {
                    owner: Owner::Local,
                    pane_id: "w1:p1".into(),
                    name: "Personal/dev/claude".into(),
                    status: Some("working".into()),
                    state_change_seq: 12,
                    cols: 124,
                    rows: 63,
                },
                Source {
                    owner: Owner::Local,
                    pane_id: "w1:p2".into(),
                    name: "Personal/dev/logs".into(),
                    status: None,
                    state_change_seq: 0,
                    cols: 124,
                    rows: 63,
                },
            ]
        );
    }

    #[test]
    fn drops_a_pane_whose_id_would_parse_as_a_flag() {
        let snap = json!({
            "focused_tab_id": "w1:t1",
            "layouts": [{"tab_id": "w1:t1", "area": {"width": 80, "height": 24}, "panes": [
                {"pane_id": "--help", "rect": {"width": 40, "height": 24}},
                {"pane_id": "w1:p2", "rect": {"width": 40, "height": 24}}
            ]}],
            "panes": [
                {"pane_id": "--help", "workspace_id": "w1", "tab_id": "w1:t1"},
                {"pane_id": "w1:p2", "workspace_id": "w1", "tab_id": "w1:t1"}
            ]
        });
        let ids: Vec<String> = parse_snapshot(&snap, &Owner::Local).unwrap().sources.into_iter().map(|s| s.pane_id).collect();
        assert_eq!(ids, ["w1:p2"]);
    }

    #[test]
    fn machine_source_has_no_hide_rule_and_a_labelled_title() {
        let mut source = Source {
            owner: Owner::Local,
            pane_id: "w1:p1".into(),
            name: "ws/tab/claude".into(),
            status: None,
            state_change_seq: 0,
            cols: 80,
            rows: 24,
        };
        assert_eq!(source.hide_rule(), Some("w1:p1"));
        assert_eq!(source.title(), "ws/tab/claude");
        assert_eq!(source.key().to_string(), "w1:p1");
        source.owner = Owner::Machine(crate::machine::test_machine("af84", "gpu"));
        assert_eq!(Source::from_info(source.owner.clone(), "w1:p1".into(), &source.info()), Some(source.clone()));
        assert_eq!(Source::from_info(Owner::Local, "w1:p1".into(), &json!({"name": "x", "cols": 0, "rows": 9})), None);
        assert_eq!(source.hide_rule(), None);
        assert_eq!(source.title(), "[gpu] ws/tab/claude");
        assert_eq!(source.key().to_string(), "w1:p1@af84");
    }
}

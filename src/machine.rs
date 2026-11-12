//! Which herdr server owns a source pane, and how to reach it. Every source-scoped call
//! (list, observe, jump, size re-read) goes through `Owner`; nothing else in the crate
//! knows that `herdr --machine`, `ssh`, or the remote herdr path exist.

use crate::herdr::{self, Snapshot};
use crate::state;
use serde_json::{json, Value};
use std::fmt;
use std::io;
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
use std::sync::Arc;

/// A saved SSH machine from `herdr machine list --json`, enabled ones only.
#[derive(Debug, PartialEq, Eq)]
pub struct Machine {
    /// What `--machine` and a stored `PIP_SOURCE` use; stable across label renames.
    pub id: String,
    pub label: String,
    /// Raw ssh destination.
    target: String,
    /// Remote herdr session name.
    session: String,
}

/// The herdr server a source pane lives on. Pane ids are scoped to one server.
#[derive(Debug, Clone, PartialEq)]
pub enum Owner {
    /// The server this peek runs on, reached over `HERDR_SOCKET_PATH`.
    Local,
    Machine(Arc<Machine>),
}

impl Owner {
    pub fn machine(&self) -> Option<&Arc<Machine>> {
        match self {
            Owner::Local => None,
            Owner::Machine(machine) => Some(machine),
        }
    }

    pub fn label(&self) -> Option<&str> {
        self.machine().map(|m| m.label.as_str())
    }

    /// Every pane on this server. For a machine this is an ssh exec (0.3 to 0.5 s warm, up to
    /// the 10 s connect timeout cold), so the peek loop only calls it from a thread.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        match self {
            Owner::Local => herdr::snapshot(),
            Owner::Machine(m) => {
                let output = herdr_cli().args(["--machine", &m.id, "api", "snapshot"]).output()?;
                if !output.status.success() {
                    return Err(io::Error::other(cli_failure(&output)));
                }
                parse_api_snapshot(&output.stdout, self)
            }
        }
    }

    /// Moves focus to `pane_id` on this server. For a machine this changes that server's
    /// focus only. herdr's `--machine` commands focus a pane by id only through
    /// `agent focus`, so a plain shell on a machine cannot be jumped to.
    pub fn focus(&self, pane_id: &str) -> io::Result<()> {
        match self {
            Owner::Local => herdr::call("pane.focus", json!({"pane_id": pane_id})).map(drop),
            Owner::Machine(m) => {
                let output = herdr_cli().args(["--machine", &m.id, "agent", "focus", pane_id]).output()?;
                match output_error(&output) {
                    _ if output.status.success() => Ok(()),
                    Some((code, _)) if code == "agent_not_found" => {
                        Err(io::Error::other("jump needs an agent pane"))
                    }
                    _ => Err(io::Error::other(cli_failure(&output))),
                }
            }
        }
    }

    /// The program and arguments that stream `terminal.frame` NDJSON for `pane_id`.
    pub fn observe_command(&self, pane_id: &str, cols: u16, rows: u16) -> io::Result<Command> {
        let argv = match self {
            Owner::Local => {
                let mut argv = vec![herdr_bin()];
                argv.extend(observe_args(pane_id, cols, rows));
                argv
            }
            Owner::Machine(m) => remote_observe_argv(m, &remote_herdr(m), pane_id, cols, rows)?,
        };
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        Ok(command)
    }
}

/// A source's address: `w1:p3` for Local, `w1:p3@gpu` for a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceKey {
    /// Machine id, or the id or label a user typed in `PIP_SOURCE`; `None` is Local.
    pub machine: Option<String>,
    pub pane_id: String,
}

impl fmt::Display for SourceKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.machine {
            None => write!(f, "{}", self.pane_id),
            Some(machine) => write!(f, "{}@{machine}", self.pane_id),
        }
    }
}

impl FromStr for SourceKey {
    type Err = io::Error;

    /// Splits on the first `@`: pane ids never contain one, machine labels might.
    fn from_str(s: &str) -> io::Result<Self> {
        let (pane_id, machine) = match s.split_once('@') {
            Some((pane_id, machine)) => (pane_id, Some(machine)),
            None => (s, None),
        };
        if machine == Some("") || check_pane_id(pane_id).is_err() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad source {s:?}")));
        }
        Ok(SourceKey { machine: machine.map(str::to_string), pane_id: pane_id.to_string() })
    }
}

/// A pane id herdr's CLI takes as an argument: one that starts with `-` would parse as a flag.
pub fn check_pane_id(id: &str) -> io::Result<&str> {
    if id.is_empty() || id.starts_with('-') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad pane id {id:?}")));
    }
    Ok(id)
}

/// The enabled machines this server's herdr knows, in catalog order. Empty when the list
/// fails or the herdr has no `machine` command, so the peek then works as it did before.
pub fn catalog() -> Vec<Arc<Machine>> {
    match herdr_cli().args(["machine", "list", "--json"]).output() {
        Ok(output) if output.status.success() => parse_machine_list(&output.stdout),
        _ => Vec::new(),
    }
}

/// The owner a key names. A machine may be named by id or label.
pub fn resolve(key: &SourceKey, catalog: &[Arc<Machine>]) -> io::Result<Owner> {
    let Some(name) = &key.machine else { return Ok(Owner::Local) };
    catalog
        .iter()
        .find(|m| &m.id == name || &m.label == name)
        .map(|m| Owner::Machine(Arc::clone(m)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("machine {name} not found")))
}

fn parse_machine_list(json: &[u8]) -> Vec<Arc<Machine>> {
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(json) else { return Vec::new() };
    rows.iter()
        .filter(|row| row["enabled"].as_bool().unwrap_or(true))
        .filter_map(|row| {
            let id = row["id"].as_str().filter(|id| !id.is_empty())?;
            let target = row["target"].as_str().filter(|target| !target.is_empty())?;
            Some(Arc::new(Machine {
                id: id.to_string(),
                label: row["label"].as_str().filter(|l| !l.is_empty()).unwrap_or(id).to_string(),
                target: target.to_string(),
                session: row["session"].as_str().unwrap_or("default").to_string(),
            }))
        })
        .collect()
}

fn parse_api_snapshot(stdout: &[u8], owner: &Owner) -> io::Result<Snapshot> {
    let response: Value = serde_json::from_slice(stdout)?;
    if let Some((_, message)) = api_error(stdout) {
        return Err(io::Error::other(message));
    }
    herdr::parse_snapshot(&response["result"]["snapshot"], owner)
        .ok_or_else(|| io::Error::other("api snapshot: unexpected shape"))
}

/// `(code, message)` of a herdr `{"error": ...}` response.
fn api_error(json: &[u8]) -> Option<(String, String)> {
    let response: Value = serde_json::from_slice(json).ok()?;
    let error = response.get("error")?;
    let code = error["code"].as_str().unwrap_or("error").to_string();
    let message = error["message"].as_str().filter(|m| !m.is_empty()).map_or_else(|| code.clone(), str::to_string);
    Some((code, message))
}

/// A CLI verb prints an API error as JSON on stderr; `api snapshot` may carry one in its
/// response on stdout.
fn output_error(output: &Output) -> Option<(String, String)> {
    api_error(&output.stderr).or_else(|| api_error(&output.stdout))
}

/// Why a herdr CLI call failed, in one line: an API error's message, else the first line of
/// stderr (usage and ssh errors).
fn cli_failure(output: &Output) -> String {
    output_error(output)
        .map(|(_, message)| message)
        .or_else(|| first_line(&output.stderr).map(|line| unwrap_debug_error(&line)))
        .unwrap_or_else(|| "failed".to_string())
}

/// herdr prints a failed `--machine` connection as a Rust debug value,
/// `Error: Custom { kind: Other, error: "machine 'gpu': <reason>" }`. The caller already
/// names the machine, so only the reason is kept.
fn unwrap_debug_error(line: &str) -> String {
    let message = line
        .strip_prefix("Error: Custom {")
        .and_then(|rest| rest.split_once("error: \""))
        .and_then(|(_, message)| message.strip_suffix("\" }"))
        .unwrap_or(line);
    let reason = message.strip_prefix("machine '").and_then(|rest| rest.split_once("': ")).map(|(_, reason)| reason);
    reason.unwrap_or(message).to_string()
}

/// The first non-empty line of a child's stderr.
pub fn first_line(stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr).lines().map(str::trim).find(|line| !line.is_empty()).map(str::to_string)
}

fn observe_args(pane_id: &str, cols: u16, rows: u16) -> Vec<String> {
    ["terminal", "session", "observe", pane_id, "--cols", &cols.to_string(), "--rows", &rows.to_string()]
        .map(str::to_string)
        .to_vec()
}

/// `herdr --machine` refuses `observe`, so the stream runs over plain ssh. BatchMode turns
/// a password prompt into a failure instead of a hang in a float that takes no input; the
/// keepalive detects a dead link, which `-T` alone does not.
fn remote_observe_argv(m: &Machine, remote_herdr: &str, pane_id: &str, cols: u16, rows: u16) -> io::Result<Vec<String>> {
    // The script reaches the remote login shell as one single-quoted word. POSIX shells and
    // fish read it the same only while no value holds `'` or `\`, so such values are refused
    // rather than given a second encoding.
    for (what, value) in [("session", m.session.as_str()), ("herdr path", remote_herdr), ("pane id", pane_id)] {
        if value.contains(['\'', '\\']) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{what} {value:?} holds ' or \\")));
        }
    }
    let mut observe = vec![sh_quote(remote_herdr)];
    if m.session != "default" {
        observe.extend([sh_quote("--session"), sh_quote(&m.session)]);
    }
    observe.extend(observe_args(pane_id, cols, rows).iter().map(|arg| sh_quote(arg)));
    let script = stdin_watched(&observe.join(" "));
    let mut argv: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]
        .into_iter()
        .chain(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=2", "-T", "--"])
        .map(str::to_string)
        .collect();
    argv.extend([m.target.clone(), format!("sh -c {}", sh_quote(&script))]);
    Ok(argv)
}

/// A POSIX sh script that runs `observe` until it exits or this script's stdin closes.
/// An observer on an idle pane outlives a dropped ssh, so a watcher on ssh's stdin kills it.
/// When the observer exits by itself, the script ends the watcher, which could otherwise
/// signal a reused pid later, and exits, which ends the ssh session. A background job's
/// stdin is /dev/null, hence fd 3. Run through `sh -c` because the login shell may be fish.
fn stdin_watched(observe: &str) -> String {
    format!(
        "exec 3<&0; {observe} </dev/null 3<&- & o=$!; \
         {{ cat <&3 & c=$!; trap \"kill $c; exit\" TERM; wait $c; kill $o; }} >/dev/null 2>&1 & w=$!; \
         exec 3<&-; wait $o; s=$?; kill $w 2>/dev/null; exit $s"
    )
}

/// One word for a POSIX shell, whatever `s` holds.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The herdr executable on `m`: the path herdr itself resolved and cached in its private
/// ssh-metadata file, else `herdr` on the remote PATH, which a non-interactive ssh shell
/// often lacks.
fn remote_herdr(m: &Machine) -> String {
    let path = state::state_home().map(|home| home.join("herdr/client/ssh-metadata").join(format!("{}.json", m.id)));
    path.and_then(|path| std::fs::read(path).ok())
        .and_then(|json| cached_executable(&json, m))
        .unwrap_or_else(|| "herdr".to_string())
}

/// herdr trusts a cached path only for the target and session it was resolved for.
fn cached_executable(json: &[u8], m: &Machine) -> Option<String> {
    let cached: Value = serde_json::from_slice(json).ok()?;
    if cached["target"] != m.target.as_str() || cached["session"] != m.session.as_str() {
        return None;
    }
    cached["metadata"]["executable"].as_str().filter(|path| !path.is_empty()).map(str::to_string)
}

fn herdr_bin() -> String {
    std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string())
}

fn herdr_cli() -> Command {
    let mut command = Command::new(herdr_bin());
    command.stdin(Stdio::null());
    command
}

#[cfg(test)]
pub fn test_machine(id: &str, label: &str) -> Arc<Machine> {
    Arc::new(Machine { id: id.into(), label: label.into(), target: label.into(), session: "default".into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn machine(session: &str) -> Machine {
        Machine { id: "a8d8".into(), label: "linuxpc".into(), target: "buildhost1".into(), session: session.into() }
    }

    #[test]
    fn source_key_round_trips_local_and_machine() {
        let local: SourceKey = "w1:p3".parse().unwrap();
        assert_eq!(local, SourceKey { machine: None, pane_id: "w1:p3".into() });
        let remote: SourceKey = "w1:p3@gpu".parse().unwrap();
        assert_eq!(remote.machine.as_deref(), Some("gpu"));
        assert_eq!(remote.pane_id, "w1:p3");
        assert_eq!(local.to_string(), "w1:p3");
        assert_eq!(remote.to_string(), "w1:p3@gpu");
        assert_eq!("w1:p3@me@host".parse::<SourceKey>().unwrap().machine.as_deref(), Some("me@host"));
        assert!("@gpu".parse::<SourceKey>().is_err());
        assert!("w1:p3@".parse::<SourceKey>().is_err());
        assert!("".parse::<SourceKey>().is_err());
        assert!("--help".parse::<SourceKey>().is_err());
        assert!("-w1@gpu".parse::<SourceKey>().is_err());
        assert_eq!(check_pane_id("w1:p-1").unwrap(), "w1:p-1");
    }

    #[test]
    fn machine_list_keeps_enabled_rows_and_defaults_label_and_session() {
        let json = br#"[
            {"id":"af84","label":"gpu","target":"gpu","session":"default","enabled":true,"selected":false},
            {"id":"off","label":"old","target":"old","session":"default","enabled":false},
            {"id":"a8d8","label":"","target":"buildhost1","enabled":true},
            {"id":"","label":"broken","target":"x","enabled":true},
            {"id":"nt","label":"no-target","enabled":true}
        ]"#;
        let machines = parse_machine_list(json);
        assert_eq!(machines.len(), 2);
        assert_eq!(*machines[0], Machine { id: "af84".into(), label: "gpu".into(), target: "gpu".into(), session: "default".into() });
        assert_eq!(*machines[1], Machine { id: "a8d8".into(), label: "a8d8".into(), target: "buildhost1".into(), session: "default".into() });
        assert!(parse_machine_list(b"not json").is_empty());
    }

    #[test]
    fn resolve_accepts_id_or_label_and_names_a_missing_machine() {
        let catalog = vec![Arc::new(machine("default"))];
        let by = |name: &str| resolve(&SourceKey { machine: Some(name.into()), pane_id: "w1:p1".into() }, &catalog);
        assert_eq!(by("a8d8").unwrap(), Owner::Machine(Arc::clone(&catalog[0])));
        assert_eq!(by("linuxpc").unwrap(), Owner::Machine(Arc::clone(&catalog[0])));
        assert_eq!(by("gpu").unwrap_err().to_string(), "machine gpu not found");
        assert_eq!(resolve(&"w1:p1".parse().unwrap(), &catalog).unwrap(), Owner::Local);
    }

    #[test]
    fn api_snapshot_unwraps_result_and_tags_owner() {
        let owner = Owner::Machine(Arc::new(machine("default")));
        let stdout = json!({"id": "cli", "result": {"type": "snapshot", "snapshot": {
            "focused_pane_id": "w1:p1",
            "focused_tab_id": "w1:t1",
            "workspaces": [], "tabs": [], "agents": [],
            "layouts": [{"tab_id": "w1:t1", "area": {"width": 100, "height": 40},
                         "panes": [{"pane_id": "w1:p1", "rect": {"width": 100, "height": 40}}]}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1"}]
        }}})
        .to_string();
        let snap = parse_api_snapshot(stdout.as_bytes(), &owner).unwrap();
        assert_eq!(snap.sources.len(), 1);
        assert_eq!(snap.sources[0].owner, owner);
        assert_eq!(snap.sources[0].key().to_string(), "w1:p1@a8d8");
    }

    #[test]
    fn failures_name_the_api_error_or_the_first_stderr_line() {
        let output = |code: i32, stdout: &str, stderr: &str| Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let api = r#"{"error":{"code":"agent_not_found","message":"agent target w9:p9 not found"},"id":"cli"}"#;
        assert_eq!(cli_failure(&output(1, "", api)), "agent target w9:p9 not found");
        assert_eq!(cli_failure(&output(1, api, "")), "agent target w9:p9 not found");
        assert_eq!(output_error(&output(1, "", api)).unwrap().0, "agent_not_found");
        let ssh = "\nssh: connect to host 192.0.2.1 port 22: Operation timed out\nmore\n";
        assert_eq!(cli_failure(&output(255, "", ssh)), "ssh: connect to host 192.0.2.1 port 22: Operation timed out");
        assert_eq!(cli_failure(&output(1, "", "")), "failed");
        let wrapped = "Error: Custom { kind: Other, error: \"machine 'deadhost': remote platform detection failed: ssh: \
                       connect to host 192.0.2.1 port 22: Operation timed out\" }";
        assert_eq!(
            cli_failure(&output(1, "", wrapped)),
            "remote platform detection failed: ssh: connect to host 192.0.2.1 port 22: Operation timed out"
        );
        let refused = parse_api_snapshot(api.as_bytes(), &Owner::Local).err().unwrap();
        assert_eq!(refused.to_string(), "agent target w9:p9 not found");
    }

    #[test]
    fn remote_observe_runs_a_quoted_script_over_batch_ssh_with_session_only_when_not_default() {
        let argv = remote_observe_argv(&machine("default"), "/home/me/.local/bin/herdr", "w1:p1", 100, 40).unwrap();
        assert_eq!(
            argv[..12],
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15", "-o",
             "ServerAliveCountMax=2", "-T", "--", "buildhost1"]
        );
        assert_eq!(argv.len(), 13);
        let observe = "'/home/me/.local/bin/herdr' 'terminal' 'session' 'observe' 'w1:p1' '--cols' '100' '--rows' '40'";
        assert_eq!(argv[12], format!("sh -c {}", sh_quote(&stdin_watched(observe))));
        let argv = remote_observe_argv(&machine("work"), "herdr", "w1:p1", 80, 24).unwrap();
        assert!(argv[12].contains("'\\''herdr'\\'' '\\''--session'\\'' '\\''work'\\'' "), "{}", argv[12]);
    }

    fn watched(observe: &str) -> std::process::Child {
        Command::new("sh")
            .args(["-c", &stdin_watched(observe)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn exits_soon(child: &mut std::process::Child) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn closing_stdin_kills_the_observer() {
        use std::io::BufRead;
        let mut child = watched(r#"sh -c "echo \$\$; exec sleep 30""#);
        let mut pid = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut pid).unwrap();
        drop(child.stdin.take());
        assert!(exits_soon(&mut child), "script outlived its stdin");
        let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap();
        assert!(!alive.success(), "observer {} still running", pid.trim());
    }

    #[test]
    fn an_observer_that_exits_ends_the_script_and_its_watcher() {
        use std::io::Write;
        let mut child = watched("sleep 0.3");
        assert!(exits_soon(&mut child), "script outlived its observer");
        let mut stdin = child.stdin.take().unwrap();
        let write = stdin.write_all(b"x\n").and_then(|()| stdin.flush());
        assert_eq!(write.unwrap_err().kind(), io::ErrorKind::BrokenPipe, "a watcher still reads stdin");
    }

    #[test]
    fn remote_observe_refuses_a_value_the_remote_shell_could_misread() {
        let err = |m: &Machine, herdr: &str, pane: &str| remote_observe_argv(m, herdr, pane, 80, 24).unwrap_err().to_string();
        assert_eq!(err(&machine("work's"), "herdr", "w1:p1"), r#"session "work's" holds ' or \"#);
        assert_eq!(err(&machine("default"), r"C:\herdr", "w1:p1"), r#"herdr path "C:\\herdr" holds ' or \"#);
        assert_eq!(err(&machine("default"), "herdr", "w1:p'1"), r#"pane id "w1:p'1" holds ' or \"#);
    }

    #[test]
    fn sh_quote_survives_a_round_trip_through_sh() {
        for word in ["plain", "it's", "a b", "$HOME", "`x`", "'\\'"] {
            let out = std::process::Command::new("sh").args(["-c", &format!("printf %s {}", sh_quote(word))]).output();
            assert_eq!(String::from_utf8(out.unwrap().stdout).unwrap(), word);
        }
    }

    #[test]
    fn cached_executable_requires_matching_target_and_session() {
        let m = machine("default");
        let file = |target: &str, session: &str| {
            json!({"version": 1, "target": target, "session": session,
                   "metadata": {"os": "linux", "executable": "/home/me/.local/bin/herdr"}})
            .to_string()
        };
        assert_eq!(cached_executable(file("buildhost1", "default").as_bytes(), &m).as_deref(), Some("/home/me/.local/bin/herdr"));
        assert_eq!(cached_executable(file("other", "default").as_bytes(), &m), None);
        assert_eq!(cached_executable(file("buildhost1", "work").as_bytes(), &m), None);
        assert_eq!(cached_executable(b"{", &m), None);
    }
}

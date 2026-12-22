//! 端口与进程: who owns a listening port, and what is eating the CPU.
//!
//! Two host capabilities do the work:
//!
//! - `shell.exec` runs `lsof` + `ps` (macOS) or `netstat` + `tasklist`
//!   (Windows). Both are read-only queries; the host shows one permission
//!   prompt for the capability, and "always allow" makes it permanent.
//! - `process.kill` stops a process after a second click on the same row.
//!
//! The plugin never parses a shell string: `shell.exec` takes an argv array,
//! and the parsers here are pure functions with fixtures in the tests, so the
//! two platforms are covered without a live machine.
//!
//! # Why a window and not just search results
//!
//! Search results answer "which process is on :3000" in one keystroke, but the
//! follow-up question is always "and what else is running?". The window keeps
//! the port list and the process list side by side as two filters, with a
//! refresh that re-reads both without closing anything.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

const PLUGIN_ID: &str = "dev.flint.ports";
/// Marker in the low half of a row id: this row is a process, not a port.
/// Ports are `u16`, so this value can never collide with a real port.
const PROC_MARKER: u64 = u32::MAX as u64;
/// How old a snapshot may be before a keystroke re-reads it.
const SCAN_TTL: Duration = Duration::from_secs(2);
/// How long "结束" waits for the second click that confirms it.
const KILL_CONFIRM: Duration = Duration::from_secs(5);
/// An old snapshot is not worth showing on open: re-read it instead.
const OPEN_TTL: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Wire framing: 4-byte big-endian length, then UTF-8 JSON.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

fn main() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut app = App::default();

    while let Some(request) = read_frame(&mut reader)? {
        let response = match request.method.as_str() {
            "query" => {
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({ "id": request.id, "result": { "items": app.query(text) } })
            }
            "open_window" => json!({
                "id": request.id,
                "result": app.open_window(&request.params, &mut reader, &mut writer)
            }),
            "window_event" => json!({
                "id": request.id,
                "result": app.window_event(&request.params, &mut reader, &mut writer)
            }),
            "close_window" => {
                app.window = None;
                json!({ "id": request.id, "result": {} })
            }
            // `detail` is ⌘Enter in the launcher; this plugin has no detail
            // pane, and an explicit empty answer beats an unknown-method error.
            "detail" => json!({ "id": request.id, "result": {} }),
            other => json!({ "id": request.id, "error": format!("unknown method {other}") }),
        };
        write_frame(&mut writer, &response)?;
    }
    Ok(())
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<Option<Request>> {
    let Some(value) = read_raw(reader)? else {
        return Ok(None);
    };
    let request: Request = serde_json::from_value(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(request))
}

fn read_raw(reader: &mut impl Read) -> std::io::Result<Option<Value>> {
    let mut header = [0u8; 4];
    if reader.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > 16 * 1024 * 1024 {
        return Ok(None);
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let value: Value = serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

fn write_frame(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value)?;
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

/// One listening socket. `addr` keeps the form the OS printed (`*:3000`,
/// `127.0.0.1:5432`), because "all interfaces" and "loopback only" are
/// different answers to "why can't I reach it".
#[derive(Debug, Clone, PartialEq)]
struct Port {
    port: u16,
    addr: String,
    pid: u32,
    name: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Proc {
    pid: u32,
    cpu: f32,
    mem_kb: u64,
    cmd: String,
}

#[derive(Debug, Default)]
struct Snapshot {
    ports: Vec<Port>,
    procs: Vec<Proc>,
    at: Option<Instant>,
}

impl Snapshot {
    fn age(&self) -> Option<Duration> {
        self.at.map(|at| at.elapsed())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Ports,
    Processes,
}

#[derive(Default)]
struct App {
    snapshot: Snapshot,
    mode: Mode,
    query: String,
    status: Option<String>,
    /// `(pid, at)`: the row whose 结束 chip is waiting for its second click.
    pending_kill: Option<(u32, Instant)>,
    window: Option<u64>,
    /// A scan has finished at least once, so `shell.exec` is granted and the
    /// open path may read the machine inline instead of asking for a click.
    scanned_ok: bool,
}

impl App {
    /// Launcher results. Pure cache: `query` has a 400 ms budget and the first
    /// `shell.exec` may block on a permission prompt, so this path never
    /// spawns anything. Until the window has been used once, only the entry
    /// itself is returned.
    fn query(&self, text: &str) -> Vec<Value> {
        let needle = text.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }

        let mut items = Vec::new();
        const ALIASES: &[&str] = &[
            "端口",
            "端口与进程",
            "ports",
            "port",
            "进程",
            "listening",
            "占用",
        ];
        let alias_hit = ALIASES
            .iter()
            .any(|alias| alias.contains(&needle) || needle.contains(alias));
        if alias_hit {
            let exact = ALIASES.iter().any(|alias| *alias == needle);
            items.push(json!({
                "id": 0,
                "title": "端口与进程",
                "subtitle": "谁占用了端口 · 结束进程 · 看 CPU 与内存",
                "icon": { "kind": "symbol", "name": "network" },
                "actions": [{ "id": "open", "title": "打开", "kind": "open_window", "primary": true }],
                "score": if exact { 1000.0 } else { 700.0 },
                "source": PLUGIN_ID
            }));
        }

        // A port lookup only makes sense once there is data to look at.
        let numeric = needle.chars().all(|c| c.is_ascii_digit());
        if numeric && needle.len() >= 2 {
            for row in self.port_rows(&needle).into_iter().take(6) {
                let exact = row.port.to_string() == needle;
                items.push(json!({
                    "id": row_id(row.pid, Some(row.port)),
                    // The launcher's result rows have no caption column (only
                    // the plugin window's list does), so the port goes in the
                    // title; without it ":3306" and ":33060" read identically.
                    "title": format!("{} · :{}", row.name, row.port),
                    "subtitle": format!("PID {}", row.pid),
                    "icon": { "kind": "symbol", "name": "network" },
                    "actions": [{ "id": "open", "title": "打开", "kind": "open_window", "primary": true }],
                    "score": if exact { 950.0 } else { 900.0 },
                    "source": PLUGIN_ID
                }));
            }
        } else if !numeric && needle.len() >= 2 {
            for row in self.port_rows(&needle).into_iter().take(6) {
                items.push(json!({
                    "id": row_id(row.pid, Some(row.port)),
                    "title": format!("{} · :{}", row.name, row.port),
                    "subtitle": format!("PID {} · {}", row.pid, row.addrs.join(" / ")),
                    "icon": { "kind": "symbol", "name": "network" },
                    "actions": [{ "id": "open", "title": "打开", "kind": "open_window", "primary": true }],
                    "score": 880.0,
                    "source": PLUGIN_ID
                }));
            }
        }
        items
    }

    /// The window's initial state. Reached from the launcher entry and from a
    /// specific port/process row, which is why the item id is decoded here:
    /// searching `3000` then Enter should open the window already filtered.
    fn open_window(
        &mut self,
        params: &Value,
        reader: &mut impl Read,
        writer: &mut impl Write,
    ) -> Value {
        if let Some(id) = params
            .get("item")
            .and_then(|item| item.get("id"))
            .and_then(Value::as_u64)
            && id != 0
        {
            let (pid, port) = decode_id(id);
            match port {
                Some(port) => self.query = port.to_string(),
                None => {
                    if let Some(proc) = self.snapshot.procs.iter().find(|p| p.pid == pid) {
                        self.query = short_name(&proc.cmd);
                    }
                }
            }
        } else {
            self.query.clear();
        }
        self.status = None;
        self.pending_kill = None;
        self.mode = Mode::Ports;

        if !self.scanned_ok {
            // The first `shell.exec` waits for a human. `open_window` only has
            // three seconds, so ask for a click instead of letting the window
            // silently fail to appear.
            self.status = Some(
                "首次使用：点「开始扫描」并允许运行 lsof / ps（选「始终允许」只问一次）"
                    .to_string(),
            );
        } else if self.snapshot.age().is_none_or(|age| age > OPEN_TTL) {
            self.rescan(reader, writer);
        }

        json!({
            "title": "端口与进程",
            "icon": { "kind": "symbol", "name": "network" },
            "input_label": "过滤端口 / 进程",
            "input": self.query.clone(),
            "view": self.build_view(),
            "retention": "Session",
            "size_hint": [760, 480]
        })
    }

    fn window_event(
        &mut self,
        params: &Value,
        reader: &mut impl Read,
        writer: &mut impl Write,
    ) -> Value {
        if let Some(window) = params.get("window").and_then(Value::as_u64) {
            self.window = Some(window);
        }
        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("Input");

        match kind {
            "Input" | "Submit" => {
                self.query = text.to_string();
                if self.snapshot.age().is_none_or(|age| age > SCAN_TTL) {
                    self.rescan(reader, writer);
                }
            }
            "Action" => {
                let action = params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item = params.get("item").and_then(Value::as_u64);
                self.handle_action(reader, writer, item, &action);
            }
            "Refresh" => self.rescan(reader, writer),
            "Close" => {
                self.window = None;
                self.status = None;
                self.pending_kill = None;
            }
            _ => {}
        }

        json!({ "view": self.build_view() })
    }

    fn handle_action(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        item: Option<u64>,
        action: &str,
    ) {
        match (item, action) {
            (Some(id), "copy") => self.copy_row(reader, writer, id),
            (Some(id), "reveal") => self.reveal_row(reader, writer, id),
            (Some(id), "kill") => self.kill_row(reader, writer, id),
            (Some(id), _) => self.copy_row(reader, writer, id),
            (None, "refresh") => {
                let before = self.snapshot.at;
                self.rescan(reader, writer);
                if self.snapshot.at != before && self.snapshot.at.is_some() {
                    self.status = Some("已刷新".to_string());
                }
            }
            (None, "notice") => self.status = None,
            (None, other) if other.starts_with("filter:") => {
                self.mode = if other == "filter:procs" {
                    Mode::Processes
                } else {
                    Mode::Ports
                };
                self.status = None;
                self.pending_kill = None;
                if self.snapshot.age().is_none_or(|age| age > SCAN_TTL) {
                    self.rescan(reader, writer);
                }
            }
            _ => {}
        }
    }

    fn rescan(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        match scan(reader, writer) {
            Ok(snapshot) => {
                self.snapshot = snapshot;
                self.scanned_ok = true;
                // A successful read retires the first-use hint and any stale
                // error: the window now shows what is actually running.
                self.status = None;
            }
            // Keep the old rows: a failed refresh is not a reason to blank a
            // window that was showing the truth a second ago.
            Err(error) => {
                eprintln!("ports: scan failed: {error}");
                self.status = Some(error);
            }
        }
    }

    fn copy_row(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let (pid, port) = decode_id(id);
        let text = match port {
            Some(port) => copy_addr(&self.snapshot.ports, pid, port),
            None => self.command_line(reader, writer, pid),
        };
        if text.is_empty() {
            self.status = Some("这一行已经没有数据了，点「刷新」重读".to_string());
            return;
        }
        match ask_host(
            reader,
            writer,
            "clipboard.write",
            json!({ "text": text }),
        ) {
            Ok(_) => self.status = Some(format!("已复制：{}", shorten(&text, 60))),
            Err(error) => self.status = Some(format!("复制失败：{error}")),
        }
    }

    /// Reveal the program behind a row in Finder (macOS) or Explorer
    /// (Windows). The executable path is read on demand: the process list
    /// keeps only `ucomm`, so the path would be one more column nobody reads
    /// until they click.
    fn reveal_row(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let (pid, port) = decode_id(id);
        let name = match port {
            Some(port) => self
                .snapshot
                .ports
                .iter()
                .find(|item| item.pid == pid && item.port == port)
                .map(|item| item.name.clone())
                .unwrap_or_else(|| pid.to_string()),
            None => self
                .snapshot
                .procs
                .iter()
                .find(|proc| proc.pid == pid)
                .map(|proc| short_name(&proc.cmd))
                .unwrap_or_else(|| pid.to_string()),
        };
        match executable_path(pid, reader, writer) {
            Ok(path) if !path.is_empty() => {
                let target = bundle_path(&path);
                match reveal(&target, reader, writer) {
                    Ok(()) => self.status = Some(format!("已在 Finder 中定位：{target}")),
                    Err(error) => self.status = Some(format!("定位失败：{error}")),
                }
            }
            // A system process owned by root answers with an empty path; the
            // pid is still killable, but there is nothing to show in Finder.
            Ok(_) => self.status = Some(format!("读不到 {name}（PID {pid}）的程序位置")),
            Err(error) => self.status = Some(format!("定位失败：{error}")),
        }
    }

    /// The full command line for one pid.
    ///
    /// The scan keeps only `ucomm` so `ps` output stays under the host's
    /// output cap; the arguments are read here, once, for the row the user
    /// actually copied.
    fn command_line(
        &self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        pid: u32,
    ) -> String {
        #[cfg(target_os = "macos")]
        {
            let pid_text = pid.to_string();
            if let Ok(output) = shell(
                reader,
                writer,
                "/bin/ps",
                &["-p", &pid_text, "-o", "command="],
            ) {
                let line = output.trim();
                if !line.is_empty() {
                    return line.to_string();
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (reader, writer);
        self.snapshot
            .procs
            .iter()
            .find(|proc| proc.pid == pid)
            .map(|proc| proc.cmd.clone())
            .unwrap_or_default()
    }

    /// Kill is destructive and the host's confirmation is a permission grant,
    /// not a per-call prompt. A second click on the same row within five
    /// seconds is the confirmation.
    fn kill_row(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let (pid, port) = decode_id(id);
        if pid <= 1 {
            self.status = Some("这个进程不能结束".to_string());
            return;
        }
        let name = match port {
            Some(port) => self
                .snapshot
                .ports
                .iter()
                .find(|item| item.pid == pid && item.port == port)
                .map(|item| item.name.clone())
                .unwrap_or_else(|| pid.to_string()),
            None => self
                .snapshot
                .procs
                .iter()
                .find(|proc| proc.pid == pid)
                .map(|proc| short_name(&proc.cmd))
                .unwrap_or_else(|| pid.to_string()),
        };

        let confirmed = self
            .pending_kill
            .is_some_and(|(pending, at)| pending == pid && at.elapsed() < KILL_CONFIRM);
        if !confirmed {
            self.pending_kill = Some((pid, Instant::now()));
            self.status = Some(format!(
                "再点一次「结束」确认结束 {name}（PID {pid}）"
            ));
            return;
        }

        self.pending_kill = None;
        // The confirmation can take seconds. A process that exited in between
        // must not be signalled, and a stale row must not survive: re-read the
        // machine before asking for the kill.
        self.rescan(reader, writer);
        if !self.pid_present(pid) {
            self.status = Some(format!("{name}（PID {pid}）已经不在了，列表已刷新"));
            return;
        }
        match ask_host(reader, writer, "process.kill", json!({ "pid": pid })) {
            Ok(_) => {
                // Rescan first: it retires stale notices, and the success
                // message must be the one left on screen afterwards.
                self.rescan(reader, writer);
                self.status = Some(format!("已发送结束信号：{name}（PID {pid}）"));
            }
            Err(error) => {
                let already_gone = is_already_gone(&error);
                // A failed kill still leaves a stale row on screen; refresh
                // either way so the list matches the machine.
                self.rescan(reader, writer);
                self.status = Some(if already_gone {
                    format!("{name}（PID {pid}）已经不在了，列表已刷新")
                } else {
                    format!("结束失败：{error}")
                });
            }
        }
    }

    /// Is this pid still in the last snapshot? Used right before a kill: the
    /// two-step confirmation can span seconds, and a process that exited in
    /// that window would otherwise produce a bare "No such process".
    fn pid_present(&self, pid: u32) -> bool {
        self.snapshot.procs.iter().any(|proc| proc.pid == pid)
            || self.snapshot.ports.iter().any(|port| port.pid == pid)
    }

    fn build_view(&self) -> Value {
        let needle = self.query.trim().to_lowercase();
        let all_ports = self.port_rows("");
        let all_procs = self.proc_rows("");

        let items: Vec<Value> = match self.mode {
            Mode::Ports => self
                .port_rows(&needle)
                .into_iter()
                .take(100)
                .map(port_item)
                .collect(),
            Mode::Processes => self
                .proc_rows(&needle)
                .into_iter()
                .take(100)
                .map(proc_item)
                .collect(),
        };

        let mut actions = vec![json!({
            "id": "refresh",
            "title": if self.scanned_ok { "刷新" } else { "开始扫描" },
            "kind": "custom",
            "primary": false
        })];
        if let Some(status) = &self.status {
            actions.push(json!({
                "id": "notice",
                "title": status,
                "kind": "custom",
                "primary": false
            }));
        }

        json!({
            "List": {
                "items": items,
                "filters": [
                    {
                        "id": "filter:ports",
                        "label": "监听端口",
                        "selected": self.mode == Mode::Ports,
                        "count": all_ports.len()
                    },
                    {
                        "id": "filter:procs",
                        "label": "进程",
                        "selected": self.mode == Mode::Processes,
                        "count": all_procs.len()
                    }
                ],
                "actions": actions
            }
        })
    }

    /// Listening sockets, one row per `(pid, port)`: `lsof` prints one line
    /// per address family, and two rows for the same server on `*:3000` and
    /// `[::]:3000` read like two servers. The addresses are merged instead.
    fn port_rows(&self, needle: &str) -> Vec<PortRow> {
        let procs: HashMap<u32, &Proc> = self
            .snapshot
            .procs
            .iter()
            .map(|proc| (proc.pid, proc))
            .collect();
        let mut merged: BTreeMap<(u16, u32), PortRow> = BTreeMap::new();
        for port in &self.snapshot.ports {
            let row = merged
                .entry((port.port, port.pid))
                .or_insert_with(|| PortRow {
                    pid: port.pid,
                    port: port.port,
                    name: port.name.clone(),
                    addrs: Vec::new(),
                    cmd: String::new(),
                    cpu: 0.0,
                    mem_kb: 0,
                });
            if row.name.is_empty() {
                row.name = port.name.clone();
            }
            if !row.addrs.contains(&port.addr) {
                row.addrs.push(port.addr.clone());
            }
        }
        let mut rows: Vec<PortRow> = merged
            .into_values()
            .map(|mut row| {
                if let Some(proc) = procs.get(&row.pid) {
                    row.cpu = proc.cpu;
                    row.mem_kb = proc.mem_kb;
                    row.cmd = proc.cmd.clone();
                    // `ps` knows the whole name; lsof truncates it to nine
                    // characters ("Google Ch").
                    let name = short_name(&proc.cmd);
                    if !name.is_empty() {
                        row.name = name;
                    }
                }
                if row.name.is_empty() {
                    row.name = short_name(&row.cmd);
                }
                row
            })
            .collect();
        rows.retain(|row| row.matches(needle));
        rows
    }

    fn proc_rows(&self, needle: &str) -> Vec<ProcRow> {
        let mut rows: Vec<ProcRow> = self
            .snapshot
            .procs
            .iter()
            .map(|proc| ProcRow {
                pid: proc.pid,
                name: short_name(&proc.cmd),
                cpu: proc.cpu,
                mem_kb: proc.mem_kb,
                cmd: proc.cmd.clone(),
            })
            .filter(|row| row.matches(needle))
            .collect();
        rows.sort_by(|a, b| {
            b.cpu
                .total_cmp(&a.cpu)
                .then_with(|| b.mem_kb.cmp(&a.mem_kb))
        });
        rows
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

struct PortRow {
    pid: u32,
    port: u16,
    name: String,
    addrs: Vec<String>,
    cmd: String,
    cpu: f32,
    mem_kb: u64,
}

impl PortRow {
    fn matches(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        self.port.to_string().contains(needle)
            || self.name.to_lowercase().contains(needle)
            || self.pid.to_string().contains(needle)
            || self.cmd.to_lowercase().contains(needle)
            || self
                .addrs
                .iter()
                .any(|addr| addr.to_lowercase().contains(needle))
    }
}

struct ProcRow {
    pid: u32,
    name: String,
    cpu: f32,
    mem_kb: u64,
    cmd: String,
}

impl ProcRow {
    fn matches(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        self.pid.to_string().contains(needle)
            || self.name.to_lowercase().contains(needle)
            || self.cmd.to_lowercase().contains(needle)
    }
}

fn port_item(row: PortRow) -> Value {
    let title = if row.addrs.is_empty() {
        row.name.clone()
    } else {
        format!("{} · {}", row.name, row.addrs.join(" / "))
    };
    json!({
        "id": row_id(row.pid, Some(row.port)),
        "title": title,
        "caption": format!(":{}", row.port),
        "subtitle": format!("PID {}", row.pid),
        "icon": { "kind": "symbol", "name": "network" },
        "actions": [
            { "id": "copy", "title": "复制地址", "kind": "custom", "primary": true },
            { "id": "copy", "title": "复制", "kind": "custom", "primary": false },
            { "id": "reveal", "title": "定位", "kind": "custom", "primary": false },
            { "id": "kill", "title": "结束", "kind": "custom", "primary": false }
        ],
        "source": PLUGIN_ID
    })
}

fn proc_item(row: ProcRow) -> Value {
    let load = if row.cpu > 0.0 {
        format!("{:.1}% · {}", row.cpu, format_kb(row.mem_kb))
    } else {
        format_kb(row.mem_kb)
    };
    json!({
        "id": row_id(row.pid, None),
        "title": row.name,
        "caption": format!("PID {}", row.pid),
        "subtitle": load,
        "icon": { "kind": "symbol", "name": "monitor" },
        "actions": [
            { "id": "copy", "title": "复制命令", "kind": "custom", "primary": true },
            { "id": "copy", "title": "复制", "kind": "custom", "primary": false },
            { "id": "reveal", "title": "定位", "kind": "custom", "primary": false },
            { "id": "kill", "title": "结束", "kind": "custom", "primary": false }
        ],
        "source": PLUGIN_ID
    })
}

fn row_id(pid: u32, port: Option<u16>) -> u64 {
    let low = port.map(u64::from).unwrap_or(PROC_MARKER);
    ((pid as u64) << 32) | low
}

fn decode_id(id: u64) -> (u32, Option<u16>) {
    let pid = (id >> 32) as u32;
    let low = id & 0xFFFF_FFFF;
    if low == PROC_MARKER {
        (pid, None)
    } else {
        (pid, Some(low as u16))
    }
}

/// The address to put on the clipboard: a concrete one when the process
/// listens on one, `localhost:<port>` when it listens on everything (copying
/// `*:3000` would paste into a browser as a wildcard).
fn copy_addr(ports: &[Port], pid: u32, port: u16) -> String {
    let addrs: Vec<&str> = ports
        .iter()
        .filter(|item| item.pid == pid && item.port == port)
        .map(|item| item.addr.as_str())
        .collect();
    for addr in &addrs {
        if !addr.starts_with('*')
            && !addr.starts_with("0.0.0.0:")
            && !addr.starts_with("[::]:")
            && !addr.starts_with(":::")
        {
            return (*addr).to_string();
        }
    }
    format!("localhost:{port}")
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn scan(reader: &mut impl Read, writer: &mut impl Write) -> Result<Snapshot, String> {
    let ports = shell(
        reader,
        writer,
        "/usr/sbin/lsof",
        &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"],
    )?;
    // `ucomm` (the executable name) instead of `command`: a full command
    // line for every process on a busy machine runs past the host's 64 KB
    // cap, and the truncated tail is the part the user was looking for. The
    // command line is fetched per pid when the user copies it.
    let procs = shell(
        reader,
        writer,
        "/bin/ps",
        &["-Ao", "pid=,pcpu=,rss=,ucomm="],
    )?;
    Ok(Snapshot {
        ports: parse_lsof(&ports),
        procs: parse_ps(&procs),
        at: Some(Instant::now()),
    })
}

#[cfg(target_os = "windows")]
fn scan(reader: &mut impl Read, writer: &mut impl Write) -> Result<Snapshot, String> {
    let ports = shell(reader, writer, "netstat", &["-ano", "-p", "TCP"])?;
    let procs = shell(reader, writer, "tasklist", &["/fo", "csv", "/nh"])?;
    let procs = parse_tasklist(&procs);
    let mut ports = parse_netstat(&ports);
    // netstat only knows pids; tasklist has the names. One lookup table keeps
    // the port rows readable.
    let names: HashMap<u32, String> = procs
        .iter()
        .map(|proc| (proc.pid, short_name(&proc.cmd)))
        .collect();
    for port in &mut ports {
        if let Some(name) = names.get(&port.pid) {
            port.name = name.clone();
        }
    }
    Ok(Snapshot {
        ports,
        procs,
        at: Some(Instant::now()),
    })
}

/// Run one read-only command through `shell.exec`. A non-zero exit is only an
/// error when it also wrote to stderr: `lsof` exits 1 with an empty stderr
/// when nothing is listening, which is a normal answer, not a failure.
fn shell(
    reader: &mut impl Read,
    writer: &mut impl Write,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    let reply = ask_host(
        reader,
        writer,
        "shell.exec",
        json!({ "program": program, "args": args }),
    )?;
    let code = reply.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let stdout = reply.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = reply.get("stderr").and_then(Value::as_str).unwrap_or("");
    let timed_out = reply
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if timed_out {
        return Err(format!("{program} 超时，稍后再试"));
    }
    if code != 0 && !(code == 1 && stderr.trim().is_empty()) {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("{program} 退出码 {code}")
        } else {
            format!("{program} 退出码 {code}：{}", shorten(detail, 120))
        });
    }
    Ok(stdout.to_string())
}

/// Run a command and ignore its exit code. Used where success is not 0:
/// `explorer /select,` reports 1 after doing its job.
fn shell_lenient(
    reader: &mut impl Read,
    writer: &mut impl Write,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    let reply = ask_host(
        reader,
        writer,
        "shell.exec",
        json!({ "program": program, "args": args }),
    )?;
    let stdout = reply.get("stdout").and_then(Value::as_str).unwrap_or("");
    let timed_out = reply
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if timed_out {
        return Err("命令超时".to_string());
    }
    Ok(stdout.to_string())
}

fn parse_lsof(text: &str) -> Vec<Port> {
    let mut ports = Vec::new();
    let mut pid = 0u32;
    let mut name = String::new();
    for line in text.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => pid = value.trim().parse().unwrap_or(0),
            'c' => name = value.trim().to_string(),
            'n' => {
                let addr = value.trim();
                // `local->remote` is an established connection. The lsof
                // command already filters for LISTEN, but the parser stays
                // defensive: a socket with a peer is not a listening port.
                if addr.contains("->") {
                    continue;
                }
                if let Some(port) = port_from_addr(addr) {
                    ports.push(Port {
                        port,
                        addr: addr.to_string(),
                        pid,
                        name: name.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    ports
}

fn parse_ps(text: &str) -> Vec<Proc> {
    let mut procs = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(cpu), Some(mem)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        let cmd = fields.collect::<Vec<_>>().join(" ");
        if cmd.is_empty() {
            continue;
        }
        procs.push(Proc {
            pid,
            cpu: cpu.parse().unwrap_or(0.0),
            mem_kb: mem.parse().unwrap_or(0),
            cmd,
        });
    }
    procs
}

#[cfg(any(target_os = "windows", test))]
fn parse_netstat(text: &str) -> Vec<Port> {
    let mut ports = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || fields[0] != "TCP" {
            continue;
        }
        if !fields.contains(&"LISTENING") {
            continue;
        }
        let Ok(pid) = fields[fields.len() - 1].parse::<u32>() else {
            continue;
        };
        let addr = fields[1];
        if let Some(port) = port_from_addr(addr) {
            ports.push(Port {
                port,
                addr: addr.to_string(),
                pid,
                name: String::new(),
            });
        }
    }
    ports
}

#[cfg(any(target_os = "windows", test))]
fn parse_tasklist(text: &str) -> Vec<Proc> {
    let mut procs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        let fields: Vec<&str> = line.trim_matches('"').split("\",\"").collect();
        if fields.len() < 5 {
            continue;
        }
        let Ok(pid) = fields[1].parse::<u32>() else {
            continue;
        };
        let mem_kb = fields[4]
            .trim()
            .trim_end_matches(" K")
            .replace(',', "")
            .parse()
            .unwrap_or(0);
        procs.push(Proc {
            pid,
            cpu: 0.0,
            mem_kb,
            cmd: fields[0].to_string(),
        });
    }
    procs
}

fn port_from_addr(addr: &str) -> Option<u16> {
    // Established sockets print `local->remote`; the local half is the one
    // whose port is being held.
    let local = addr.split("->").next().unwrap_or(addr);
    let (_, port) = local.rsplit_once(':')?;
    port.parse().ok()
}

// ---------------------------------------------------------------------------
// Host calls and small helpers
// ---------------------------------------------------------------------------

fn ask_host(
    reader: &mut impl Read,
    writer: &mut impl Write,
    capability: &str,
    args: Value,
) -> Result<Value, String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let request = json!({
        "id": id,
        "method": "host",
        "params": { "capability": capability, "args": args }
    });
    write_frame(writer, &request).map_err(|error| error.to_string())?;

    // The host never asks while the plugin is mid-call, so the next matching
    // id is our answer; anything else would be a protocol violation.
    loop {
        let Some(value) = read_raw(reader).map_err(|error| error.to_string())? else {
            return Err("host closed the pipe".to_string());
        };
        if value.get("id").and_then(Value::as_u64) != Some(id) || value.get("method").is_some() {
            continue;
        }
        if let Some(error) = value.get("error") {
            return Err(error
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| error.to_string()));
        }
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
}

/// `node /Users/me/app/server.js` -> `node`; `/Applications/Google
/// Chrome.app/Contents/MacOS/Google Chrome --type=renderer` -> `Google
/// Chrome`. Arguments start after ` --`, and an absolute path keeps its
/// spaces - splitting on whitespace first would turn that path into `Google`.
fn short_name(cmd: &str) -> String {
    let head = cmd.split(" --").next().unwrap_or(cmd).trim();
    // A bundle path keeps the app name after `MacOS/`, spaces included:
    // `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome` is
    // "Google Chrome", not "Google". Any other command starts with its
    // executable as one token (`/usr/local/bin/node server.js`).
    let candidate = if let Some(rest) = head.split(".app/Contents/MacOS/").nth(1) {
        rest
    } else if head.contains(":\\") {
        head
    } else {
        head.split_whitespace().next().unwrap_or("")
    };
    let base = candidate.rsplit(['/', '\\']).next().unwrap_or(candidate);
    base.strip_suffix(".exe").unwrap_or(base).to_string()
}

/// The executable behind a pid. macOS `comm` is the full path (with spaces);
/// Windows has to ask PowerShell, since tasklist only has the image name.
fn executable_path(
    pid: u32,
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let pid_text = pid.to_string();
        let output = shell(reader, writer, "/bin/ps", &["-p", &pid_text, "-o", "comm="])?;
        Ok(output.trim().to_string())
    }
    #[cfg(target_os = "windows")]
    {
        let script = format!("(Get-Process -Id {pid} -ErrorAction SilentlyContinue).Path");
        let output = shell(
            reader,
            writer,
            "powershell.exe",
            &["-NoProfile", "-Command", &script],
        )?;
        Ok(output.trim().to_string())
    }
}

/// Reveal a path in the file manager. `open -R` selects the item instead of
/// launching it; Explorer uses `/select,`.
fn reveal(path: &str, reader: &mut impl Read, writer: &mut impl Write) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        shell_lenient(reader, writer, "/usr/bin/open", &["-R", path])?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let select = format!("/select,{path}");
        // Explorer exits 1 even when the selection worked, so the code is
        // not a verdict here.
        let _ = shell_lenient(reader, writer, "explorer.exe", &[&select]);
        Ok(())
    }
}

/// An app bundle's executable lives at `.app/Contents/MacOS/...`; revealing
/// the binary inside the bundle is not what "show me the program" means.
fn bundle_path(path: &str) -> String {
    match path.find(".app/") {
        Some(index) => format!("{}.app", &path[..index]),
        None => path.to_string(),
    }
}

/// `kill` on a pid that is already gone. macOS says "No such process (os
/// error 3)"; Windows' taskkill reports a different string, so match the
/// common forms rather than one platform's wording.
fn is_already_gone(error: &str) -> bool {
    let error = error.to_lowercase();
    error.contains("no such process")
        || error.contains("os error 3")
        || error.contains("not found")
}

fn format_kb(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.1} GB", kb as f64 / 1024.0 / 1024.0)
    } else if kb >= 1024 {
        format!("{:.0} MB", kb as f64 / 1024.0)
    } else {
        format!("{kb} KB")
    }
}

fn shorten(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        return single;
    }
    let mut out: String = single.chars().take(max_chars).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const LSOF: &str = "\
p4242
cnode
n*:3000
p4242
cnode
n[::1]:3000
p99
cpostgres
n127.0.0.1:5432
p1
claunchd
n127.0.0.1:22->10.0.0.2:50000
";

    #[test]
    fn lsof_fields_become_ports() {
        let ports = parse_lsof(LSOF);
        assert_eq!(ports.len(), 3, "the established socket is not listening");
        assert_eq!(ports[0].port, 3000);
        assert_eq!(ports[0].name, "node");
        assert_eq!(ports[0].pid, 4242);
        assert_eq!(ports[2].addr, "127.0.0.1:5432");
    }

    #[test]
    fn ps_rows_keep_the_whole_command() {
        let procs = parse_ps(
            "  4242   3.5  12000 node /Users/me/app/server.js --port 3000\n   99   0.1  45000 postgres -D /opt/pg\n",
        );
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].cpu, 3.5);
        assert_eq!(procs[0].mem_kb, 12000);
        assert_eq!(procs[0].cmd, "node /Users/me/app/server.js --port 3000");
    }

    #[test]
    fn netstat_listening_rows_are_ports() {
        let text = "\
Active Connections

  Proto  Local Address          Foreign Address        State           PID
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1234
  TCP    [::]:135               [::]:0                 LISTENING       1234
  TCP    127.0.0.1:3000         0.0.0.0:0              LISTENING       4242
  TCP    127.0.0.1:50000        127.0.0.1:3000         ESTABLISHED     9999
";
        let ports = parse_netstat(text);
        assert_eq!(ports.len(), 3);
        assert_eq!(ports[0].port, 135);
        assert_eq!(ports[2].pid, 4242);
    }

    #[test]
    fn tasklist_csv_keeps_memory_with_commas() {
        let procs = parse_tasklist(
            "\"node.exe\",\"4242\",\"Console\",\"1\",\"120,345 K\"\n\"Code.exe\",\"777\",\"Console\",\"1\",\"1,234,567 K\"\n",
        );
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].mem_kb, 120345);
        assert_eq!(procs[1].mem_kb, 1_234_567);
    }

    #[test]
    fn address_forms_all_yield_the_port() {
        assert_eq!(port_from_addr("*:3000"), Some(3000));
        assert_eq!(port_from_addr("[::]:3000"), Some(3000));
        assert_eq!(port_from_addr("127.0.0.1:5432"), Some(5432));
        assert_eq!(port_from_addr("localhost"), None);
    }

    #[test]
    fn row_ids_round_trip_and_keep_processes_apart() {
        let port = row_id(4242, Some(3000));
        assert_eq!(decode_id(port), (4242, Some(3000)));
        let proc = row_id(4242, None);
        assert_eq!(decode_id(proc), (4242, None));
        // A process id must not collide with port 65535 on the same pid.
        assert_ne!(proc, row_id(4242, Some(65535)));
    }

    #[test]
    fn copy_address_prefers_a_concrete_binding() {
        let ports = vec![
            Port {
                port: 3000,
                addr: "*:3000".into(),
                pid: 1,
                name: "node".into(),
            },
            Port {
                port: 3000,
                addr: "127.0.0.1:3000".into(),
                pid: 1,
                name: "node".into(),
            },
        ];
        assert_eq!(copy_addr(&ports, 1, 3000), "127.0.0.1:3000");
        assert_eq!(copy_addr(&ports[..1], 1, 3000), "localhost:3000");
    }

    #[test]
    fn a_snapshot_merges_ipv4_and_ipv6_for_one_row() {
        let app = App {
            snapshot: Snapshot {
                ports: parse_lsof(LSOF),
                procs: parse_ps("4242 0.5 1000 node server.js\n"),
                at: Some(Instant::now()),
            },
            ..App::default()
        };
        let rows = app.port_rows("3000");
        assert_eq!(rows.len(), 1, "same pid and port = one row");
        assert_eq!(rows[0].addrs, vec!["*:3000", "[::1]:3000"]);
        assert_eq!(rows[0].cmd, "node server.js");
    }

    #[test]
    fn process_rows_sort_by_cpu_then_memory() {
        let app = App {
            snapshot: Snapshot {
                ports: Vec::new(),
                procs: parse_ps(
                    "1 0.1 100 a\n2 9.0 10 b\n3 0.0 999 c\n",
                ),
                at: Some(Instant::now()),
            },
            ..App::default()
        };
        let rows = app.proc_rows("");
        assert_eq!(rows[0].pid, 2);
        assert_eq!(rows[1].pid, 1);
        assert_eq!(rows[2].pid, 3);
    }

    #[test]
    fn names_are_basenames_without_exe() {
        assert_eq!(short_name("/usr/local/bin/node server.js"), "node");
        assert_eq!(
            short_name("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --type=renderer"),
            "Google Chrome"
        );
        assert_eq!(short_name("C:\\Program Files\\Code.exe --new-window"), "Code");
        assert_eq!(short_name("python -m http.server"), "python");
        assert_eq!(short_name(""), "");
    }

    #[test]
    fn app_bundles_are_revealed_as_bundles() {
        assert_eq!(
            bundle_path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            "/Applications/Google Chrome.app"
        );
        assert_eq!(bundle_path("/opt/homebrew/bin/node"), "/opt/homebrew/bin/node");
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(format_kb(512), "512 KB");
        assert_eq!(format_kb(2048), "2 MB");
        assert_eq!(format_kb(3 * 1024 * 1024), "3.0 GB");
    }
}
